//! Simplifies outlines together, so that places that share a border still share it, and a
//! district stays inside its city (issue 80):
//!
//!   borders IN.parquet OUT.parquet TOLERANCE
//!
//! Both files have a row per outline, osm (text) and g (WKB, polygons), in degrees; for
//! tools/boundaries.mjs. TOLERANCE is in degrees too.
//!
//! OSM's outlines share their border's nodes, so its points are exactly the same in each. A
//! point can go only where every outline through it runs the same way there (the same points
//! either side). Where they don't, they meet or part, and the point stays: it's pinned. The
//! stretch between two pinned points is then the same in every outline that has it, and is
//! simplified (Douglas-Peucker) by itself, from the same end, so it's still the same after.
//!
//! What would spoil an outline pins more points, for all the outlines that have them:
//!   - a ring that'd be gone, or whose area would be over a fifth off, stays whole
//!   - lines that'd cross or touch get the furthest point each has lost back, till none do
use parquet::basic::{Compression, ConvertedType, Repetition, Type as Physical};
use parquet::data_type::{ByteArray, ByteArrayType};
use parquet::file::properties::{EnabledStatistics, WriterProperties};
use parquet::file::reader::{FileReader, SerializedFileReader};
use parquet::file::writer::SerializedFileWriter;
use parquet::record::RowAccessor;
use parquet::schema::types::Type;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
/// lon, lat, in units of 1e-7 degrees: OSM's own.
type Pt = [i32; 2];
const UNITS: f64 = 1e7;

/// Rounds of pinning more points, at most (two regions' 32,000 outlines took 7).
const ROUNDS: usize = 60;
/// The points are looked at in so many parts, to hold fewer at once.
const PARTS: u64 = 32;

struct Outline {
    osm: String,
    /// How many rings each polygon has.
    polys: Vec<usize>,
    /// Without the first point again at the end.
    rings: Vec<Box<[Pt]>>,
}
/// A ring's points that stay, by their place in it, in order round it.
type Kept = Vec<u32>;

// ---- points as keys ----

fn mix(x: u64) -> u64 {
    let x = (x ^ x >> 32).wrapping_mul(0xd6e8feb86659fd93);
    let x = (x ^ x >> 32).wrapping_mul(0xd6e8feb86659fd93);
    x ^ x >> 32
}
/// A point as a number, one to one (so a set of them is of the points themselves).
fn key(p: Pt) -> u64 {
    mix((p[0] as u32 as u64) << 32 | p[1] as u32 as u64)
}
/// (The keys are mixed already.)
#[derive(Default)]
struct Mixed(u64);
impl Hasher for Mixed {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!("only u64s")
    }
    fn write_u64(&mut self, x: u64) {
        self.0 = x;
    }
}
type Keys = HashSet<u64, BuildHasherDefault<Mixed>>;

/// f of each of 0..n, on every core, in order.
fn each<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let (next, out) = (AtomicUsize::new(0), Mutex::new(Vec::with_capacity(n)));
    std::thread::scope(|s| {
        for _ in 0..std::thread::available_parallelism().map_or(4, |n| n.get()) {
            s.spawn(|| {
                let mut mine = Vec::new();
                loop {
                    let i = next.fetch_add(1, Relaxed);
                    if i >= n {
                        break;
                    }
                    mine.push((i, f(i)));
                }
                out.lock().unwrap().extend(mine);
            });
        }
    });
    let mut out = out.into_inner().unwrap();
    out.sort_unstable_by_key(|x| x.0);
    out.into_iter().map(|x| x.1).collect()
}

// ---- simplifying ----

/// The points where outlines meet or part: with other points either side in one than in another.
fn meetings(all: &[Outline]) -> Keys {
    let parts = each(PARTS as usize, |part| {
        let (mut sides, mut pins) = (HashMap::<u64, u64, BuildHasherDefault<Mixed>>::default(), Vec::new());
        for r in all.iter().flat_map(|o| &o.rings) {
            for (i, &p) in r.iter().enumerate() {
                let k = key(p);
                if k % PARTS != part as u64 {
                    continue;
                }
                let (a, b) = (r[(i + r.len() - 1) % r.len()], r[(i + 1) % r.len()]);
                let either = mix(key(a.min(b)) ^ key(a.max(b)).rotate_left(17));
                if *sides.entry(k).or_insert(either) != either {
                    pins.push(k);
                }
            }
        }
        pins
    });
    parts.into_iter().flatten().collect()
}

/// The square of a point's distance from a stretch of line.
fn far(p: Pt, a: Pt, b: Pt) -> f64 {
    let f = |p: Pt| [p[0] as f64, p[1] as f64];
    let (p, [mut x, mut y], b) = (f(p), f(a), f(b));
    let (dx, dy) = (b[0] - x, b[1] - y);
    if dx != 0.0 || dy != 0.0 {
        let t = (((p[0] - x) * dx + (p[1] - y) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        (x, y) = (x + dx * t, y + dy * t);
    }
    (p[0] - x).powi(2) + (p[1] - y).powi(2)
}
/// The furthest of a ring's points strictly between two of them (as counted on, past its end).
fn furthest(r: &[Pt], from: usize, to: usize) -> Option<(usize, f64)> {
    let at = |i: usize| r[i % r.len()];
    let mut best = None;
    for i in from + 1..to {
        let d = far(at(i), at(from), at(to));
        if best.is_none_or(|(_, b)| d > b) {
            best = Some((i, d));
        }
    }
    best
}

fn simplify(r: &[Pt], pins: &Keys, tol: f64) -> Kept {
    let n = r.len();
    let mut cuts: Vec<usize> = (0..n).filter(|&i| pins.contains(&key(r[i]))).collect();
    if cuts.is_empty() {
        // (A ring none meets: from the same point, whichever it starts at.)
        cuts.push((0..n).min_by_key(|&i| r[i]).unwrap_or(0));
    }
    cuts.push(cuts[0] + n);
    let mut out = Vec::new();
    for c in cuts.windows(2) {
        // Each stretch read the same way round, whichever way its outline goes.
        let (from, to) = (c[0], c[1]);
        let at = |i: usize| r[i % n];
        let back = (at(to), at(to - 1)) < (at(from), at(from + 1));
        let line: Vec<Pt> = if back { (from..=to).rev().map(at).collect() } else { (from..=to).map(at).collect() };
        let mut keep = vec![false; line.len()];
        keep[0] = true; // (Its other end begins the next.)
        let mut left = vec![(0, line.len() - 1)];
        while let Some((a, b)) = left.pop() {
            let mut best = (0, tol * tol);
            for i in a + 1..b {
                let d = far(line[i], line[a], line[b]);
                if d > best.1 {
                    best = (i, d);
                }
            }
            if best.0 > 0 {
                keep[best.0] = true;
                left.extend([(a, best.0), (best.0, b)]);
            }
        }
        let last = line.len() - 1;
        keep[if back { last } else { 0 }] = true;
        keep[if back { 0 } else { last }] = false;
        out.extend((0..=last).filter(|&i| keep[if back { last - i } else { i }]).map(|i| ((from + i) % n) as u32));
    }
    out
}

/// Twice a ring's area.
fn area(r: impl ExactSizeIterator<Item = Pt>) -> f64 {
    let pts: Vec<[f64; 2]> = r.map(|p| [p[0] as f64, p[1] as f64]).collect();
    let Some(&[x, y]) = pts.first() else { return 0.0 };
    (0..pts.len()).map(|i| (pts[i], pts[(i + 1) % pts.len()])).map(|(a, b)| (a[0] - x) * (b[1] - y) - (b[0] - x) * (a[1] - y)).sum::<f64>().abs()
}

// ---- what a simplified outline got wrong ----

/// Which side of a→b a point is: 0, on its line.
fn side(a: Pt, b: Pt, p: Pt) -> i32 {
    let d = |p: Pt, q: Pt| [q[0] as i128 - p[0] as i128, q[1] as i128 - p[1] as i128];
    let (u, v) = (d(a, b), d(a, p));
    (u[0] * v[1] - u[1] * v[0]).signum() as i32
}
fn between(a: Pt, b: Pt, p: Pt) -> bool {
    (0..2).all(|k| a[k].min(b[k]) <= p[k] && p[k] <= a[k].max(b[k]))
}
/// Whether two of an outline's lines meet, but at an end of both (as mapped, they may there).
fn clash(a: Pt, b: Pt, c: Pt, d: Pt) -> bool {
    let shared = [(a, b, c, d), (a, b, d, c), (b, a, c, d), (b, a, d, c)].into_iter().find(|x| x.0 == x.2);
    if let Some((_, x, _, y)) = shared {
        // One along the other.
        return side(a, b, c) == 0 && side(a, b, d) == 0 && (x == y || !between(x, y, if a == c || a == d { a } else { b }));
    }
    let (p, q, r, s) = (side(a, b, c), side(a, b, d), side(c, d, a), side(c, d, b));
    (p * q < 0 && r * s < 0) || (p == 0 && between(a, b, c)) || (q == 0 && between(a, b, d)) || (r == 0 && between(c, d, a)) || (s == 0 && between(c, d, b))
}

/// The points an outline needs back.
fn wanted(o: &Outline, kept: &[Kept]) -> Vec<u64> {
    let mut out = Vec::new();
    for (r, k) in o.rings.iter().zip(kept) {
        if k.len() < r.len() {
            let (was, is) = (area(r.iter().copied()), area(k.iter().map(|&i| r[i as usize])));
            if k.len() < 3 || (was - is).abs() > was / 5.0 {
                out.extend(r.iter().map(|&p| key(p)));
            }
        }
    }
    if !out.is_empty() {
        return out;
    }
    // Every line, from the west: each is looked at beside those that reach it.
    struct Line {
        a: Pt,
        b: Pt,
        ring: usize,
        from: usize,
        to: usize,
    }
    let mut lines = Vec::new();
    for (ring, (r, k)) in o.rings.iter().zip(kept).enumerate() {
        for i in 0..k.len() {
            let from = k[i] as usize;
            let to = k[(i + 1) % k.len()] as usize;
            lines.push(Line { a: r[from], b: r[to], ring, from, to: if to > from { to } else { to + r.len() } });
        }
    }
    lines.sort_unstable_by_key(|l| l.a[0].min(l.b[0]));
    let mut near: Vec<usize> = Vec::new();
    for i in 0..lines.len() {
        let l = &lines[i];
        let west = l.a[0].min(l.b[0]);
        near.retain(|&j| lines[j].a[0].max(lines[j].b[0]) >= west);
        for &j in &near {
            let m = &lines[j];
            if l.a[1].max(l.b[1]) < m.a[1].min(m.b[1]) || m.a[1].max(m.b[1]) < l.a[1].min(l.b[1]) || !clash(l.a, l.b, m.a, m.b) {
                continue;
            }
            for x in [l, m] {
                let r = &o.rings[x.ring];
                out.extend(furthest(r, x.from, x.to).map(|(i, _)| key(r[i % r.len()])));
            }
        }
        near.push(i);
    }
    out
}

/// Every outline's rings, simplified.
fn together(all: &[Outline], tol: f64) -> Vec<Vec<Kept>> {
    let mut pins = meetings(all);
    let (points, met) = (all.iter().flat_map(|o| &o.rings).map(|r| r.len()).sum::<usize>(), pins.len());
    let done = |i: usize, pins: &Keys| {
        let kept: Vec<Kept> = all[i].rings.iter().map(|r| simplify(r, pins, tol)).collect();
        let more = wanted(&all[i], &kept);
        (kept, more)
    };
    let (mut kept, more): (Vec<_>, Vec<_>) = each(all.len(), |i| done(i, &pins)).into_iter().unzip();
    let mut more: Keys = more.into_iter().flatten().filter(|k| !pins.contains(k)).collect();
    let (mut rounds, mut back) = (0, 0);
    while !more.is_empty() && rounds < ROUNDS {
        (rounds, back) = (rounds + 1, back + more.len());
        pins.extend(&more);
        // Those with any of them, again.
        let again = each(all.len(), |i| all[i].rings.iter().any(|r| r.iter().any(|&p| more.contains(&key(p)))).then(|| done(i, &pins)));
        more.clear();
        for (i, a) in again.into_iter().enumerate() {
            if let Some((k, m)) = a {
                kept[i] = k;
                more.extend(m.into_iter().filter(|k| !pins.contains(k)));
            }
        }
    }
    let left: usize = kept.iter().flatten().map(|k| k.len()).sum();
    println!("borders: {} outlines, {points} points to {left}; {met} where borders meet, {back} put back in {rounds} rounds{}", all.len(), if more.is_empty() { "" } else { ", and some still cross" });
    kept
}

// ---- WKB ----

fn read_wkb(b: &mut &[u8], polys: &mut Vec<usize>, rings: &mut Vec<Box<[Pt]>>) -> Res<()> {
    fn take<const N: usize>(b: &mut &[u8]) -> Res<[u8; N]> {
        let (x, rest) = b.split_first_chunk::<N>().ok_or("WKB cut short")?;
        *b = rest;
        Ok(*x)
    }
    let int = |b: &mut &[u8]| take::<4>(b).map(|x| u32::from_le_bytes(x) as usize);
    if take::<1>(b)? != [1] {
        return Err("WKB that isn't little-endian".into());
    }
    match int(b)? {
        3 => {
            let (n, before) = (int(b)?, rings.len());
            for _ in 0..n {
                let len = int(b)?;
                let mut r = Vec::with_capacity(len);
                for _ in 0..len {
                    let mut c = || take::<8>(b).map(|x| (f64::from_le_bytes(x) * UNITS).round() as i32);
                    let p = [c()?, c()?];
                    if r.last() != Some(&p) {
                        r.push(p);
                    }
                }
                if r.len() > 1 && r.first() == r.last() {
                    r.pop();
                }
                if r.len() >= 3 {
                    rings.push(r.into_boxed_slice());
                } else if rings.len() == before {
                    // (No outside: nor holes in it.)
                    return Err("a polygon with no area".into());
                }
            }
            if rings.len() > before {
                polys.push(rings.len() - before);
            }
        }
        6 | 7 => {
            for _ in 0..int(b)? {
                read_wkb(b, polys, rings)?;
            }
        }
        t => return Err(format!("WKB type {t}: only polygons").into()),
    }
    Ok(())
}
fn wkb(o: &Outline, kept: &[Kept]) -> Vec<u8> {
    let mut out = Vec::new();
    let int = |out: &mut Vec<u8>, n: usize| out.extend((n as u32).to_le_bytes());
    if o.polys.len() != 1 {
        out.push(1);
        int(&mut out, 6);
        int(&mut out, o.polys.len());
    }
    let mut rings = o.rings.iter().zip(kept);
    for &n in &o.polys {
        out.push(1);
        int(&mut out, 3);
        int(&mut out, n);
        for (r, k) in rings.by_ref().take(n) {
            int(&mut out, k.len() + 1);
            for &i in k.iter().chain(&k[..1]) {
                r[i as usize].iter().for_each(|&c| out.extend((c as f64 / UNITS).to_le_bytes()));
            }
        }
    }
    out
}

// ---- the files ----

fn read(file: &str) -> Res<Vec<Outline>> {
    let groups = SerializedFileReader::new(File::open(file)?)?.num_row_groups();
    let read = each(groups, |i| -> Res<Vec<Outline>> {
        let f = SerializedFileReader::new(File::open(file)?)?;
        let group = f.get_row_group(i)?;
        let mut out = Vec::new();
        for row in group.get_row_iter(None)? {
            let row = row?;
            let (osm, g) = (row.get_string(0)?.clone(), row.get_bytes(1)?);
            let (mut polys, mut rings) = (Vec::new(), Vec::new());
            read_wkb(&mut g.data(), &mut polys, &mut rings).map_err(|e| format!("{osm}: {e}"))?;
            out.push(Outline { osm, polys, rings });
        }
        Ok(out)
    });
    let mut out = Vec::new();
    for r in read {
        out.extend(r?);
    }
    Ok(out)
}

fn write(file: &str, all: &[Outline], kept: &[Vec<Kept>]) -> Res<()> {
    let col = |name, as_: ConvertedType| Type::primitive_type_builder(name, Physical::BYTE_ARRAY).with_repetition(Repetition::REQUIRED).with_converted_type(as_).build().map(Arc::new);
    let schema = Type::group_type_builder("schema").with_fields(vec![col("osm", ConvertedType::UTF8)?, col("g", ConvertedType::NONE)?]).build()?;
    let props = WriterProperties::builder().set_compression(Compression::UNCOMPRESSED).set_dictionary_enabled(false).set_statistics_enabled(EnabledStatistics::None).build();
    let mut w = SerializedFileWriter::new(File::create(file)?, Arc::new(schema), Arc::new(props))?;
    const ROWS: usize = 4096;
    for (all, kept) in all.chunks(ROWS).zip(kept.chunks(ROWS)) {
        let gs = each(all.len(), |i| ByteArray::from(wkb(&all[i], &kept[i])));
        let mut group = w.next_row_group()?;
        for values in [all.iter().map(|o| ByteArray::from(o.osm.as_str())).collect(), gs] {
            let mut c = group.next_column()?.ok_or("no column")?;
            c.typed::<ByteArrayType>().write_batch(&values, None, None)?;
            c.close()?;
        }
        group.close()?;
    }
    w.close()?;
    Ok(())
}

fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [from, to, tol] = &args[..] else { return Err("borders IN.parquet OUT.parquet TOLERANCE".into()) };
    let all = read(from)?;
    let kept = together(&all, tol.parse::<f64>()? * UNITS);
    write(to, &all, &kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outline(rings: &[&[Pt]]) -> Outline {
        Outline { osm: "r1".into(), polys: vec![rings.len()], rings: rings.iter().map(|r| (*r).into()).collect() }
    }
    fn pts(o: &Outline, k: &[Kept]) -> Vec<Vec<Pt>> {
        o.rings.iter().zip(k).map(|(r, k)| k.iter().map(|&i| r[i as usize]).collect()).collect()
    }
    /// A wiggly line from a to b, neither in it.
    fn wiggle(a: Pt, b: Pt, n: i32) -> Vec<Pt> {
        (1..n).map(|i| [a[0] + (b[0] - a[0]) / n * i + i * 7919 % 13, a[1] + (b[1] - a[1]) / n * i + i * 104729 % 17]).collect()
    }

    #[test]
    fn a_border_is_the_same_in_each_that_has_it() {
        let (s, n) = ([5000, 0], [5000, 9000]);
        let mid = wiggle(s, n, 90);
        let west: Vec<Pt> = [[0, 0], s].into_iter().chain(mid.iter().copied()).chain([n, [0, 9000]]).collect();
        // (The other way round, and from another point.)
        let mut east: Vec<Pt> = [n].into_iter().chain(mid.iter().rev().copied()).chain([s, [9000, 0], [9000, 9000]]).collect();
        east.rotate_left(40);
        let all = [outline(&[&west]), outline(&[&east])];
        let kept = together(&all, 9.0);
        let on = |i: usize| -> Vec<Pt> {
            let mut v: Vec<Pt> = pts(&all[i], &kept[i])[0].iter().copied().filter(|p| mid.contains(p)).collect();
            v.sort_by_key(|p| p[1]);
            v
        };
        assert!(on(0).len() > 1 && on(0).len() < mid.len(), "{} of {}", on(0).len(), mid.len());
        assert_eq!(on(0), on(1));
    }

    #[test]
    fn a_ring_none_meets_is_the_same_wherever_it_starts_and_whichever_way() {
        let r: Vec<Pt> = (0..400).map(|i| (i as f64 * std::f64::consts::TAU / 400.0).sin_cos()).map(|(s, c)| [(c * 1e4) as i32, (s * 1e4) as i32]).collect();
        let mut s = r.clone();
        s.reverse();
        s.rotate_left(123);
        let kept = [&r, &s].map(|r| {
            let mut v: Vec<Pt> = simplify(r, &Keys::default(), 100.0).iter().map(|&i| r[i as usize]).collect();
            v.sort();
            v
        });
        assert!(kept[0].len() < 60);
        assert_eq!(kept[0], kept[1]);
    }

    #[test]
    fn a_tiny_ring_stays_whole() {
        let tiny: [Pt; 5] = [[0, 0], [4, 1], [5, 5], [2, 7], [0, 4]];
        let all = [outline(&[&[[-1000, -1000], [1000, -1000], [1000, 1000], [-1000, 1000]], &tiny])];
        assert_eq!(together(&all, 100.0)[0][1].len(), 5);
    }

    #[test]
    fn lines_that_would_cross_get_points_back() {
        // A hole's tip in a bump of the outside that's under the tolerance.
        let outside: Vec<Pt> = vec![[0, 0], [1000, 0], [1050, -90], [1100, 0], [2000, 0], [2000, 2000], [0, 2000]];
        let hole: Vec<Pt> = vec![[1050, -50], [1200, 500], [900, 500]];
        let all = [outline(&[&outside, &hole])];
        let raw = simplify(&outside, &Keys::default(), 100.0);
        assert!(!raw.contains(&2), "it goes, alone");
        let kept = together(&all, 100.0);
        assert!(kept[0][0].contains(&2), "{kept:?}");
        assert!(wanted(&all[0], &kept[0]).is_empty());
    }

    #[test]
    fn which_lines_clash() {
        let c = |a, b, c, d| clash(a, b, c, d) && clash(b, a, c, d) && clash(c, d, b, a);
        assert!(c([0, 0], [2, 2], [0, 2], [2, 0]), "cross");
        assert!(c([0, 0], [4, 0], [2, 0], [2, 3]), "touch");
        assert!(c([0, 0], [4, 0], [2, 0], [6, 0]), "along");
        assert!(c([0, 0], [4, 0], [0, 0], [2, 0]), "back along, from the same end");
        assert!(c([0, 0], [4, 0], [4, 0], [0, 0]), "the same");
        for (a, b, c, d) in [([0, 0], [4, 0], [4, 0], [8, 0]), ([0, 0], [4, 0], [4, 0], [5, 5]), ([0, 0], [4, 0], [0, 1], [4, 1]), ([0, 0], [4, 0], [5, 0], [6, 0])] {
            assert!(!clash(a, b, c, d) && !clash(b, a, d, c), "{a:?} {b:?} {c:?} {d:?}");
        }
    }

    #[test]
    fn wkb_is_read_as_written() {
        let mut o = outline(&[&[[0, 0], [9, 0], [9, 9], [0, 9]], &[[2, 2], [4, 2], [4, 4]]]);
        o.rings.push([[-1_799_999_999, 899_999_999], [-1_799_999_990, 899_999_999], [-1_799_999_990, 899_999_990]].into());
        o.polys.push(1);
        let kept: Vec<Kept> = o.rings.iter().map(|r| (0..r.len() as u32).collect()).collect();
        let (mut polys, mut rings) = (Vec::new(), Vec::new());
        read_wkb(&mut &wkb(&o, &kept)[..], &mut polys, &mut rings).unwrap();
        assert_eq!((polys, rings), (o.polys, o.rings));
    }
}
