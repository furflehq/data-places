// Cuts a boundary build's .fgb into the pieces its pointer lists (`pieces`, where each
// starts: tools/boundaries.mjs boundaryIndex), as boundaries-<version>.<n>.bin:
//
//   node tools/pieces.mjs boundaries.json boundaries.fgb DIR

import { closeSync, mkdirSync, openSync, readFileSync, readSync, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

export function writePieces({ pieces = [], fgb }, file, dir) {
  mkdirSync(dir, { recursive: true });
  const size = statSync(file).size;
  const fd = openSync(file, "r");
  try {
    pieces.forEach((start, n) => {
      const buf = Buffer.alloc((pieces[n + 1] ?? size) - start);
      if (readSync(fd, buf, 0, buf.length, start) !== buf.length) throw new Error(`${file}: ends before piece ${n} does`);
      writeFileSync(join(dir, fgb.replace(/fgb$/, `${n}.bin`)), buf);
    });
  } finally {
    closeSync(fd);
  }
  return pieces.length;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [pointer, file, dir] = process.argv.slice(2);
  console.log(`${writePieces(JSON.parse(readFileSync(pointer, "utf8")), file, dir)} pieces`);
}
