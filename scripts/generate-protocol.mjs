// Writes what is derived from docs/protocol/v1.schema.json. With --check, only fails if something is out of date.
import assert from 'node:assert/strict';
import { readFile, writeFile } from 'node:fs/promises';
import { documentTables } from './protocol/doc-tables.mjs';
import { wireTypes } from './protocol/wire-types.mjs';

const file = (path) => new URL(`../${path}`, import.meta.url);
const read = (path) => readFile(file(path), 'utf8');

const schema = JSON.parse(await read('docs/protocol/v1.schema.json'));
const generated = {
  'packages/node/test/generated/protocol.ts': () => wireTypes(schema),
  'docs/PROTOCOL.md': (document) => documentTables(schema, document),
};

for (const [path, generate] of Object.entries(generated)) {
  const current = await read(path);
  const expected = generate(current);
  if (process.argv.includes('--check'))
    assert.ok(current === expected, `${path} is out of date; run \`yarn generate:protocol\``);
  else await writeFile(file(path), expected);
}
