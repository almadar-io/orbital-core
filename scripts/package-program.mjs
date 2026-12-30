#!/usr/bin/env node
/**
 * Lay out the npm packages for a program `orb` runs (a shell, orb-desktop):
 *
 *   <out>/<platform>/   @almadar/<name>-<platform>  bin/<binary>[.exe] + the repo's templates
 *   <out>/meta/         @almadar/<name>             orbProgram + optionalDependencies on each platform
 *
 * The platform package carries the binary and, beside it, `templates/<name>/` for
 * every `templates/*` dir of the repo and `templates/almadar-renderers-<shell>` for a
 * renderer pack (`renderers/<x>/package.json`) — where the program looks
 * (`orbital_core::renderer_packs::shell_template`, `<exe>/../templates`).
 *
 * Usage:
 *   node package-program.mjs platform --name orb-shell-rust --binary <path> --platform darwin-arm64 \
 *        --version 18.0.0 --repo <shell repo root> --out <dir> [--shell rust]
 *   node package-program.mjs meta --name orb-shell-rust --version 18.0.0 --repo <shell repo root> --out <dir> \
 *        --kind shell --shell rust --describe <host binary> --platforms darwin-arm64,darwin-x64,linux-x64,linux-arm64,windows-x64
 *   node package-program.mjs stage --name orb-shell-rust --from <dir of cargo target dirs, one per build> --profile dist --version 18.0.0 --platforms <a,b,…> \
 *        --repo <shell repo root> --out <dir> --kind shell --shell rust [--libc musl|gnu] [--generated <dir>,…] [--add-on <crate>=<file>]
 *        the stated platforms from the build trees under --from (the meta names all five whatever is staged): strips each binary into <out>/symbols, then the platform packages and meta;
 *        templates take only git-tracked files plus the --generated repo-relative dirs (built outputs such as the web client);
 *        --ios-native-gpu <dir> takes the iPhone libraries from <dir>/<target>/<profile> and ships them packed in the meta package;
 *        --add-on ships the Node add-on of <crate> beside the binary as <file>, on Linux from its gnu build
 */
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { createHash } from 'node:crypto';
import { fileURLToPath } from 'node:url';

export const PLATFORMS = {
  'darwin-arm64': { os: 'darwin', cpu: 'arm64', build: () => 'darwin', target: () => 'aarch64-apple-darwin', exe: '' },
  'darwin-x64': { os: 'darwin', cpu: 'x64', build: () => 'darwin', target: () => 'x86_64-apple-darwin', exe: '' },
  'linux-x64': { os: 'linux', cpu: 'x64', build: (libc) => (libc === 'gnu' ? 'linux-gnu' : 'linux'), target: (libc) => `x86_64-unknown-linux-${libc}`, exe: '' },
  'linux-arm64': { os: 'linux', cpu: 'arm64', build: (libc) => (libc === 'gnu' ? 'linux-gnu' : 'linux'), target: (libc) => `aarch64-unknown-linux-${libc}`, exe: '' },
  'windows-x64': { os: 'win32', cpu: 'x64', build: () => 'windows', target: () => 'x86_64-pc-windows-msvc', exe: '.exe' },
};

/** The package platform a binary built for this machine runs on. */
export function hostPlatform(os = process.platform, cpu = process.arch) {
  const found = Object.entries(PLATFORMS).find(([, p]) => p.os === os && p.cpu === cpu);
  if (!found) throw new Error(`no package platform for ${os}-${cpu}`);
  return found[0];
}

/** The IR range a shell accepts, from its own `describe` answer: what `orb update` checks against the orb's `--ir-version`. */
export function irRange(description) {
  const ir = description?.irVersions;
  if (!Number.isInteger(ir?.min) || !Number.isInteger(ir?.max)) throw new Error(`the shell's describe answer has no irVersions { min, max }`);
  return { min: ir.min, max: ir.max };
}

function describeShell(binary) {
  return JSON.parse(execFileSync(binary, ['describe']).toString());
}

const packIosLibrary = path.join(path.dirname(fileURLToPath(import.meta.url)), '../../../scripts/native/ios-native-library.sh');
const splitSymbols = path.join(path.dirname(fileURLToPath(import.meta.url)), 'split-symbols.sh');

export function args(argv) {
  const out = { _: argv[0] };
  for (let i = 1; i < argv.length; i += 2) {
    if (!argv[i].startsWith('--') || argv[i + 1] === undefined) throw new Error(`bad argument ${argv[i]}`);
    out[argv[i].slice(2)] = argv[i + 1];
  }
  return out;
}

function need(a, key) {
  if (!a[key]) throw new Error(`--${key} is required for ${a._}`);
  return a[key];
}

function write(file, value) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, `${JSON.stringify(value, null, 2)}\n`);
}

/**
 * The files a package may take from a working tree: what git tracks, plus the declared generated dirs (repo-relative),
 * so a local build's ignored outputs never ship. Absent for a clean checkout, which ships everything it holds.
 */
export function trackedFiles(repo, generated) {
  const tracked = execFileSync('git', ['-C', repo, 'ls-files', '-z'], { maxBuffer: 1024 * 1024 * 256 }).toString().split('\0').filter(Boolean);
  return { files: new Set(tracked.map((f) => path.join(repo, f))), generated: generated.map((g) => path.join(repo, g)) };
}

export function shipsFrom(tree, p, isDir) {
  if (!tree) return true;
  if (tree.generated.some((g) => p === g || p.startsWith(`${g}${path.sep}`))) return true;
  return isDir || tree.files.has(p);
}

// Repo-only dev entries never ship; the scaffold generator skips the same names (is_excluded_scaffold_entry, base/src/backend/shell.rs).
export function repoOnly(name) {
  return ['node_modules', '.git', 'target', '.turbo', '.gitmodules', '.github', '.githooks', '.vscode', '.idea', '.npmignore', 'pnpm-lock.yaml'].includes(name);
}

function copyDir(from, to, tree) {
  fs.cpSync(from, to, {
    recursive: true,
    filter: (p) => !repoOnly(path.basename(p)) && shipsFrom(tree, p, fs.statSync(p).isDirectory()),
  });
}

function crateVersion(repo) {
  const manifest = fs.readFileSync(path.join(repo, 'Cargo.toml'), 'utf8');
  const section = manifest.split(/^\[package\]\s*$/m)[1]?.split(/^\[/m)[0];
  const version = /^version\s*=\s*"([^"]+)"/m.exec(section ?? '')?.[1];
  if (!version) throw new Error(`${repo}/Cargo.toml has no package version`);
  return version;
}

function nativeGpuContract(repo) {
  return JSON.parse(fs.readFileSync(path.join(repo, 'renderers/native/contract.json'), 'utf8'));
}

// A check builds before any version file is bumped, so only a publish can hold Cargo.toml to the tag.
export function androidVersionRefusal(crate, version, mode) {
  if (mode === 'check' || crate === version) return null;
  return `orb-shell-android tag ${version} does not match Cargo.toml package version ${crate}`;
}

function copyLegal(dir) {
  for (const file of ['LICENSE', 'NOTICE']) fs.copyFileSync(new URL(`../${file}`, import.meta.url), path.join(dir, file));
}

function platform(a) {
  const name = need(a, 'name');
  const plat = need(a, 'platform');
  const target = PLATFORMS[plat];
  if (!target) throw new Error(`unknown platform ${plat} (expected ${Object.keys(PLATFORMS).join(', ')})`);
  const binary = need(a, 'binary');
  const repo = a.repo;
  if (name === 'orb-shell-android') {
    const refusal = androidVersionRefusal(crateVersion(need(a, 'repo')), need(a, 'version'), a['release-mode']);
    if (refusal) throw new Error(refusal);
  }
  const exe = path.basename(binary);
  const dir = path.join(need(a, 'out'), plat);
  const tree = a.tree;
  fs.mkdirSync(path.join(dir, 'bin'), { recursive: true });
  fs.copyFileSync(binary, path.join(dir, 'bin', exe));
  fs.chmodSync(path.join(dir, 'bin', exe), 0o755);
  if (repo) {
    const templates = path.join(repo, 'templates');
    for (const t of fs.existsSync(templates) ? fs.readdirSync(templates) : []) {
      copyDir(path.join(templates, t), path.join(dir, 'templates', t), tree);
    }
    const renderers = path.join(repo, 'renderers');
    for (const r of fs.existsSync(renderers) ? fs.readdirSync(renderers) : []) {
      if (fs.existsSync(path.join(renderers, r, 'package.json'))) {
        copyDir(path.join(renderers, r), path.join(dir, 'templates', `almadar-renderers-${need(a, 'shell')}`), tree);
      }
    }
  }
  if (name === 'orb-shell-android' && !a['android-native-gpu']) {
    throw new Error('orb-shell-android requires --android-native-gpu for a clean-install package');
  }
  if (a['android-native-gpu']) {
    if (name !== 'orb-shell-android') throw new Error('--android-native-gpu is only valid for orb-shell-android');
    copyDir(path.join(repo, 'renderers/native/template'), path.join(dir, 'templates/android-native-gpu'), tree);
  }
  if (name === 'orb-shell-ios' && !a['ios-native-gpu']) {
    throw new Error('orb-shell-ios requires --ios-native-gpu for a clean-install package');
  }
  if (a['ios-native-gpu']) {
    if (name !== 'orb-shell-ios') throw new Error('--ios-native-gpu is only valid for orb-shell-ios');
    copyDir(path.join(repo, 'renderers/native/template'), path.join(dir, 'templates/ios-native-gpu'), tree);
  }
  if (a['android-native-gpu-mode'] && !a['android-native-gpu']) {
    throw new Error('--android-native-gpu-mode requires --android-native-gpu');
  }
  if (a['android-native-gpu-features'] && !a['android-native-gpu']) {
    throw new Error('--android-native-gpu-features requires --android-native-gpu');
  }
  write(path.join(dir, 'package.json'), {
    name: `@almadar/${name}-${plat}`,
    version: need(a, 'version'),
    description: `${name} for ${plat}`,
    license: 'Apache-2.0',
    os: [target.os],
    cpu: [target.cpu],
    bin: { [name]: `bin/${exe}` },
    publishConfig: { access: 'public' },
  });
  copyLegal(dir);
  console.log(`packaged ${dir}`);
}

/** The language versions the program is written for: the first key of the crate's [package.metadata.orb]; `orb update` installs only a program that declares one. */
function languageRange(repo) {
  const manifest = fs.readFileSync(path.join(repo, 'Cargo.toml'), 'utf8');
  const found = /\[package\.metadata\.orb\]\nlanguage = "([^"]+)"/.exec(manifest);
  if (!found) throw new Error(`${repo}/Cargo.toml has no [package.metadata.orb] language range`);
  return found[1];
}

/** The Android native GPU library ships once, in the meta package; every host's platform package finds it beside itself (G-CROSS-912). */
function nativeGpuBundle(a, metaDir) {
  const repo = need(a, 'repo');
  const contract = nativeGpuContract(repo);
  const mode = a['android-native-gpu-mode'] ?? 'production';
  if (mode !== 'production' && mode !== 'research') {
    throw new Error('--android-native-gpu-mode must be production or research');
  }
  const featureSet = mode === 'research' ? contract.researchFeatureSet : contract.productionFeatureSet;
  if (need(a, 'android-native-gpu-features') !== featureSet) {
    throw new Error(`--android-native-gpu-features must exactly match the ${mode} contract feature set: ${featureSet}`);
  }
  const library = fs.readFileSync(a['android-native-gpu']);
  if (library.length < 20 || contract.abi !== 'arm64-v8a' || library.toString('hex', 0, 6) !== '7f454c460201' || library.readUInt16LE(18) !== 183) {
    throw new Error('--android-native-gpu must be an Android arm64 ELF library');
  }
  const libraryDir = path.join(metaDir, 'native-gpu/android', contract.abi);
  fs.mkdirSync(libraryDir, { recursive: true });
  fs.writeFileSync(path.join(libraryDir, contract.library), library);
  write(path.join(metaDir, 'native-gpu/android/manifest.json'), {
    contractVersion: contract.contractVersion,
    shellVersion: crateVersion(repo),
    featureSet,
    libraries: { [contract.abi]: createHash('sha256').update(library).digest('hex') },
  });
  fs.copyFileSync(path.join(repo, 'renderers/native/contract.json'), path.join(metaDir, 'native-gpu/android/contract.json'));
}

/** The iPhone libraries ship once, in the meta package, one per target of the contract, as `make ios-native-gpu-bundle` packs them. */
function iosGpuBundle(a, metaDir) {
  const repo = need(a, 'repo');
  const contract = nativeGpuContract(repo);
  const bundle = path.join(metaDir, 'native-gpu/ios');
  const libraries = {};
  for (const target of contract.targets) {
    const built = path.join(a['ios-native-gpu'], target, need(a, 'profile'), contract.library);
    if (!fs.existsSync(built)) throw new Error(`missing build output ${built}`);
    execFileSync('bash', [packIosLibrary, built, target, contract.minIos, path.join(bundle, target)], { stdio: ['ignore', 'inherit', 'ignore'] });
    const library = path.join(bundle, target, `${contract.library}.tar.xz`);
    libraries[target] = createHash('sha256').update(fs.readFileSync(library)).digest('hex');
  }
  write(path.join(bundle, 'manifest.json'), {
    contractVersion: contract.contractVersion,
    shellVersion: crateVersion(repo),
    featureSet: contract.productionFeatureSet,
    libraries,
  });
  fs.copyFileSync(path.join(repo, 'renderers/native/contract.json'), path.join(bundle, 'contract.json'));
}

function meta(a) {
  const name = need(a, 'name');
  const version = need(a, 'version');
  const kind = need(a, 'kind');
  if (kind !== 'shell' && kind !== 'desktop') throw new Error(`--kind must be shell or desktop, got ${kind}`);
  const program = kind === 'shell' ? { kind, name: need(a, 'shell') } : { kind };
  program.language = languageRange(need(a, 'repo'));
  if (kind === 'shell') program.ir = a.ir ?? irRange(describeShell(need(a, 'describe')));
  const platforms = need(a, 'platforms').split(',');
  const dir = path.join(need(a, 'out'), 'meta');
  write(path.join(dir, 'package.json'), {
    name: `@almadar/${name}`,
    version,
    description: kind === 'shell' ? `The ${program.name} shell for orb (orb add @almadar/${name}).` : 'The orb desktop program: window, render probe, screenshots.',
    license: 'Apache-2.0',
    orbProgram: program,
    optionalDependencies: Object.fromEntries(platforms.map((p) => [`@almadar/${name}-${p}`, version])),
    publishConfig: { access: 'public' },
  });
  if (a['android-native-gpu']) nativeGpuBundle(a, dir);
  if (a['ios-native-gpu']) iosGpuBundle(a, dir);
  copyLegal(dir);
  console.log(`packaged ${dir}`);
}

export function askedPlatforms(list) {
  const names = list.split(',');
  const unknown = names.filter((name) => !PLATFORMS[name]);
  if (unknown.length) throw new Error(`unknown platform ${unknown.join(', ')} (expected ${Object.keys(PLATFORMS).join(', ')})`);
  if (new Set(names).size !== names.length) throw new Error(`--platforms names a platform twice: ${list}`);
  return Object.keys(PLATFORMS).filter((name) => names.includes(name));
}

/** Where each platform's binary sits: the cargo target dir of its build, under `from`. */
export function builtBinary(from, profile, name, plat, libc) {
  const p = PLATFORMS[plat];
  return path.join(from, p.build(libc), p.target(libc), profile, `${name}${p.exe}`);
}

/** Where each platform's Node add-on (the cdylib of `crate`) sits; Node on Linux loads a gnu build. */
export function builtAddOn(from, profile, crate, plat) {
  const p = PLATFORMS[plat];
  const lib = crate.replaceAll('-', '_');
  const file = { darwin: `lib${lib}.dylib`, linux: `lib${lib}.so`, win32: `${lib}.dll` }[p.os];
  return path.join(from, p.build('gnu'), p.target('gnu'), profile, file);
}

/** Copy `built` into the package as `dest` and move its debug symbols to `symbols`; a Windows file brings its pdb for that step. */
function placeStripped(built, dest, symbols, pdb) {
  if (!fs.existsSync(built)) throw new Error(`missing build output ${built}`);
  if (built !== dest) fs.copyFileSync(built, dest);
  const beside = path.join(path.dirname(dest), `${path.parse(dest).name}.pdb`);
  if (pdb) fs.copyFileSync(pdb, beside);
  execFileSync('bash', [splitSymbols, dest, symbols], { stdio: 'inherit' });
  fs.rmSync(beside, { force: true });
}

export function stage(a) {
  const asked = askedPlatforms(need(a, 'platforms'));
  const name = need(a, 'name');
  const from = need(a, 'from');
  const profile = need(a, 'profile');
  const out = need(a, 'out');
  const libc = a.libc ?? 'musl';
  if (libc !== 'musl' && libc !== 'gnu') throw new Error(`--libc must be musl or gnu, got ${libc}`);
  fs.rmSync(out, { recursive: true, force: true });
  const symbols = path.join(out, 'symbols');
  const tree = trackedFiles(path.resolve(need(a, 'repo')), (a.generated ?? '').split(',').filter(Boolean));
  for (const plat of asked) {
    const binary = builtBinary(from, profile, name, plat, libc);
    if (!fs.existsSync(binary)) throw new Error(`missing build output ${binary}`);
    platform({ ...a, _: 'platform', platform: plat, binary, out: path.join(out, 'npm'), tree });
    const packaged = path.join(out, 'npm', plat, 'bin', path.basename(binary));
    const pdb = `${name.replaceAll('-', '_')}.pdb`;
    if (PLATFORMS[plat].exe) fs.copyFileSync(path.join(path.dirname(binary), pdb), path.join(path.dirname(packaged), pdb));
    execFileSync('bash', [splitSymbols, packaged, path.join(symbols, `${name}-${plat}.symbols`)], { stdio: 'inherit' });
    fs.rmSync(path.join(path.dirname(packaged), pdb), { force: true });
    if (a['add-on']) {
      const [crate, file] = a['add-on'].split('=');
      if (!crate || !file) throw new Error(`--add-on expects <crate>=<file>, got ${a['add-on']}`);
      const addOn = builtAddOn(from, profile, crate, plat);
      const addOnPdb = PLATFORMS[plat].exe ? path.join(path.dirname(addOn), `${crate.replaceAll('-', '_')}.pdb`) : undefined;
      placeStripped(addOn, path.join(out, 'npm', plat, 'bin', file), path.join(symbols, `${name}-${plat}.symbols.${path.parse(file).name}-${path.extname(file).slice(1)}`), addOnPdb);
    }
  }
  const ir = a.kind === 'shell' ? irRange(describeShell(builtBinary(from, profile, name, hostPlatform(), libc))) : undefined;
  meta({ ...a, _: 'meta', ir, platforms: Object.keys(PLATFORMS).join(','), out: path.join(out, 'npm') });
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const a = args(process.argv.slice(2));
  if (a._ === 'platform') platform(a);
  else if (a._ === 'meta') meta(a);
  else if (a._ === 'stage') stage(a);
  else throw new Error('usage: package-program.mjs platform|meta|stage …');
}
