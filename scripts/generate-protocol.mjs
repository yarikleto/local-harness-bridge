// Writes the tables of docs/PROTOCOL.md from docs/protocol/v1.schema.json. With --check, only fails if they are out of date.
import assert from 'node:assert/strict';
import { readFile, writeFile } from 'node:fs/promises';
import { documentTables } from './protocol/doc-tables.mjs';

const DOCUMENT = new URL('../docs/PROTOCOL.md', import.meta.url);
const SCHEMA = new URL('../docs/protocol/v1.schema.json', import.meta.url);

const current = await readFile(DOCUMENT, 'utf8');
const expected = documentTables(JSON.parse(await readFile(SCHEMA, 'utf8')), current);
if (process.argv.includes('--check'))
  assert.ok(current === expected, 'docs/PROTOCOL.md is out of date; run `node scripts/generate-protocol.mjs`');
else await writeFile(DOCUMENT, expected);
