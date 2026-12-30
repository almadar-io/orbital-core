import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { PLATFORMS, androidVersionRefusal, args, askedPlatforms, builtAddOn, builtBinary, hostPlatform, irRange, repoOnly, shipsFrom, stage } from './package-program.mjs';

test('only the stated platforms are staged; an unknown one is refused', () => {
  assert.deepEqual(askedPlatforms('windows-x64,linux-x64'), ['linux-x64', 'windows-x64']);
  assert.throws(() => askedPlatforms('linux-x86'), /unknown platform linux-x86/);
  assert.throws(() => askedPlatforms('linux-x64,linux-x64'), /twice/);
});

test('a stage must state its platforms, and an asked platform with no binary is an error', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'orb-stage-'));
  const a = { name: 'orb-desktop', from: path.join(dir, 'target'), profile: 'dist', out: path.join(dir, 'out'), repo: path.resolve(import.meta.dirname, '..'), kind: 'desktop', version: '1.0.0' };
  assert.throws(() => stage(a), /--platforms is required/);
  assert.throws(() => stage({ ...a, platforms: 'windows-x64' }), /missing build output .*windows\/x86_64-pc-windows-msvc/);
});

test('each build has its own cargo target dir holding its binaries at their target triples', () => {
  assert.equal(builtBinary('/t', 'dist', 'orb-shell-typescript', 'linux-arm64', 'musl'), '/t/linux/aarch64-unknown-linux-musl/dist/orb-shell-typescript');
  assert.equal(builtBinary('/t', 'dist', 'orb-shell-typescript', 'windows-x64', 'musl'), '/t/windows/x86_64-pc-windows-msvc/dist/orb-shell-typescript.exe');
  assert.equal(builtBinary('/t', 'dist', 'orb-shell-typescript', 'darwin-x64', 'musl'), '/t/darwin/x86_64-apple-darwin/dist/orb-shell-typescript');
});

test('control: a gnu program reads its Linux binary from the gnu target and leaves the others alone', () => {
  assert.equal(builtBinary('/t', 'dist', 'orb-desktop', 'linux-x64', 'gnu'), '/t/linux-gnu/x86_64-unknown-linux-gnu/dist/orb-desktop');
  assert.equal(builtBinary('/t', 'dist', 'orb-desktop', 'darwin-arm64', 'gnu'), '/t/darwin/aarch64-apple-darwin/dist/orb-desktop');
});

test('the Node add-on is read from the build that holds it: gnu on Linux, beside the binary elsewhere', () => {
  assert.equal(builtAddOn('/t', 'dist', 'orbital-node', 'linux-x64'), '/t/linux-gnu/x86_64-unknown-linux-gnu/dist/liborbital_node.so');
  assert.equal(builtAddOn('/t', 'dist', 'orbital-node', 'darwin-arm64'), '/t/darwin/aarch64-apple-darwin/dist/liborbital_node.dylib');
  assert.equal(builtAddOn('/t', 'dist', 'orbital-node', 'windows-x64'), '/t/windows/x86_64-pc-windows-msvc/dist/orbital_node.dll');
});

test('the five platforms keep their npm os and cpu', () => {
  assert.deepEqual(Object.entries(PLATFORMS).map(([name, p]) => [name, p.os, p.cpu]), [
    ['darwin-arm64', 'darwin', 'arm64'],
    ['darwin-x64', 'darwin', 'x64'],
    ['linux-x64', 'linux', 'x64'],
    ['linux-arm64', 'linux', 'arm64'],
    ['windows-x64', 'win32', 'x64'],
  ]);
});

test('arguments come as flag value pairs after the command', () => {
  assert.deepEqual(args(['stage', '--name', 'n', '--from', '/t']), { _: 'stage', name: 'n', from: '/t' });
  assert.throws(() => args(['stage', '--name']), /bad argument --name/);
});

test('a working tree ships its tracked files and its declared generated dirs, never an ignored build output', () => {
  const tree = { files: new Set(['/r/renderers/web/src/a.ts']), generated: ['/r/templates/almadar-web-client'] };
  assert.equal(shipsFrom(tree, '/r/renderers/web/src/a.ts', false), true);
  assert.equal(shipsFrom(tree, '/r/templates/almadar-web-client/assets/index.js', false), true);
  assert.equal(shipsFrom(tree, '/r/renderers/web/dist/index.js', false), false);
  assert.equal(shipsFrom(tree, '/r/templates/almadar-web-client-old/x.js', false), false, 'control: a sibling with the same prefix is not the generated dir');
});

test('control: a clean checkout with no tree filter ships everything it holds', () => {
  assert.equal(shipsFrom(undefined, '/r/renderers/web/dist/index.js', false), true);
});

test('a template lockfile never ships, since generate never copies it into an app', () => {
  assert.equal(repoOnly('pnpm-lock.yaml'), true);
  assert.equal(repoOnly('.githooks'), true);
});

test('control: the files an app is generated from still ship', () => {
  for (const name of ['package.json', 'pnpm-workspace.yaml', 'Dockerfile', '.gitignore', '.env.example']) assert.equal(repoOnly(name), false);
});

test('a shell package declares the IR range its own describe answers', () => {
  assert.deepEqual(irRange({ name: 'rust', version: '18.1.0', irVersions: { min: 3, max: 3 } }), { min: 3, max: 3 });
});

test('control: a describe without irVersions stops the packaging, so no shell ships without its contract', () => {
  assert.throws(() => irRange({ name: 'rust', version: '18.1.0' }), /irVersions/);
  assert.throws(() => irRange({ name: 'rust', irVersions: { min: 3 } }), /irVersions/);
});

test('the host platform is the package platform of this node process, and an unknown one is refused', () => {
  assert.equal(hostPlatform('darwin', 'arm64'), 'darwin-arm64');
  assert.equal(hostPlatform('win32', 'x64'), 'windows-x64');
  assert.throws(() => hostPlatform('freebsd', 'x64'), /freebsd-x64/);
});

test('a release check stages the android shell at its next version before Cargo.toml is bumped', () => {
  assert.equal(androidVersionRefusal('18.1.1', '18.2.0', 'check'), null);
});

test('control: a publish refuses an android stage whose version is not the one Cargo.toml was bumped to', () => {
  assert.match(androidVersionRefusal('18.1.1', '18.2.0', 'publish'), /18\.2\.0 does not match Cargo\.toml package version 18\.1\.1/);
  assert.equal(androidVersionRefusal('18.2.0', '18.2.0', 'publish'), null);
});

test('control: a stage named with no release mode keeps the Cargo.toml match', () => {
  assert.match(androidVersionRefusal('18.1.1', '18.2.0', undefined), /does not match/);
});
