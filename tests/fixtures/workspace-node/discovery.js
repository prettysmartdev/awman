'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = `node_modules/@awman/${process.platform}-only/discovery`;
const files = fs.readdirSync(path).sort();
assert.equal(files.length, 4096);
// Four workers keep at most 32 dependency descriptors open each (128 total).
async function worker(offset) {
  for (let i = offset; i < files.length; i += 128) {
    const handles = await Promise.all(files.slice(i, i + 32).map(f => fs.promises.open(`${path}/${f}`)));
    try { await Promise.all(handles.map(h => h.readFile())); }
    finally { await Promise.all(handles.map(h => h.close())); }
  }
}
Promise.all([0, 32, 64, 96].map(worker)).catch(e => { console.error(e); process.exitCode = 1; });
