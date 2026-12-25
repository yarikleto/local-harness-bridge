// The manifest and the lockfile name one version. Pass a release tag (v1.2.3) to require that it matches too.
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';

const read = (path) => readFile(new URL(`../${path}`, import.meta.url), 'utf8');
const crateVersion = async (path) => {
  const match = /name = "local-harness-bridge-core"\nversion = "([^"]+)"/.exec(await read(path));
  assert.ok(match, `${path} does not declare the local-harness-bridge-core version`);
  return match[1];
};

const expected = await crateVersion('core/Cargo.toml');
assert.equal(await crateVersion('core/Cargo.lock'), expected, 'core/Cargo.lock version differs from core/Cargo.toml');

const tag = process.argv[2];
if (tag !== undefined) {
  assert.equal(tag, `v${expected}`, 'release tag differs from the package version');
  assert.ok((await read('CHANGELOG.md')).includes(`## [${expected}]`), `CHANGELOG.md has no ${expected} section`);
}
console.log(`Version ${expected} is consistent.`);
