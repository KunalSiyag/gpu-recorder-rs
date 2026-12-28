'use strict';

// The Flatpak builds offline from a list made out of Cargo.lock, and the npm
// package and the crate have to carry the same version.
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const test = require('node:test');
const { version } = require('../package.json');

const root = join(__dirname, '..');
const read = (file) => readFileSync(join(root, file), 'utf8');

const locked = read('Cargo.lock').split('[[package]]').slice(1).map((block) => {
  const field = (name) => block.match(new RegExp(`^${name} = "([^"]*)"`, 'm'))?.[1];
  return { name: field('name'), version: field('version'), checksum: field('checksum') };
});

test('the Flatpak source list matches Cargo.lock', () => {
  const sources = JSON.parse(read('packaging/flatpak/cargo-sources.json'));
  const listed = sources
    .filter((source) => source.type === 'archive')
    .map((source) => `${source.url.split('/').pop()} ${source.sha256}`);
  const wanted = locked
    .filter((crate) => crate.checksum)
    .map((crate) => `${crate.name}-${crate.version}.crate ${crate.checksum}`);
  assert.deepEqual(listed.sort(), wanted.sort(), 'regenerate it: see packaging/flatpak/README.md');
});

test('the crate, the npm package, and the lock file name one version', () => {
  assert.equal(read('Cargo.toml').match(/^version = "([^"]+)"/m)[1], version);
  assert.equal(locked.find((crate) => crate.name === 'gpu-recorder-rs').version, version);
});
