#!/usr/bin/env node
// 读取两个架构的构建产物，提供下载前缀时同时生成安装索引。
// node scripts/package-plugins.mjs --check
// node scripts/package-plugins.mjs --local target/debug <本机安装包输出目录>
// node scripts/package-plugins.mjs <含 linux-amd64 和 linux-arm64 的目录> <输出目录> [Release 下载前缀]
import { strict as assert } from 'node:assert';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  mkdirSync, mkdtempSync, readFileSync, rmSync, utimesSync, writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { gzipSync } from 'node:zlib';

const root = fileURLToPath(new URL('../', import.meta.url));
const targets = { 'linux-amd64': 62, 'linux-arm64': 183 };
const machTargets = { 'macos-amd64': 0x01000007, 'macos-arm64': 0x0100000c };
const json = (file) => JSON.parse(readFileSync(join(root, file), 'utf8'));
const sha256 = (bytes) => createHash('sha256').update(bytes).digest('hex');

function manifests() {
  const index = json('plugins/index.json');
  assert.equal(index.index, 1);
  const ids = new Set();
  return index.plugins.map((summary) => {
    const { id, kind } = summary;
    assert.match(id, /^[a-z][a-z0-9-]{1,31}$/);
    assert(!ids.has(id), '重复插件 ID ' + id);
    ids.add(id);
    assert(kind === 'source' || kind === 'service');
    const plugin = json(join('plugins', kind + 's', id, 'plugin.json'));
    const { name, description, protocol, version, entry } = plugin;
    assert.equal(plugin.id, id);
    assert.equal(plugin.kind, kind);
    assert.equal(protocol, 1);
    assert.match(version, /^\d+\.\d+\.\d+(-[a-zA-Z0-9.-]+)?$/);
    assert.deepEqual(summary, { id, kind, name, description, versions: [] });
    assert.deepEqual(Object.keys(entry).sort(), Object.keys(targets));
    for (const target of Object.keys(targets)) {
      assert.equal(entry[target], 'bin/' + target + '/tv-plugin-' + id);
    }
    return plugin;
  });
}

function checkVersions(plugins) {
  const metadata = JSON.parse(execFileSync('cargo', [
    'metadata', '--locked', '--no-deps', '--format-version', '1',
  ], { cwd: root, encoding: 'utf8' }));
  const packages = new Map(metadata.packages.map((pkg) => [pkg.name, pkg.version]));
  const ids = metadata.packages.filter((pkg) => pkg.targets.some((t) => t.kind.includes('bin')))
    .map((pkg) => pkg.name).filter((name) => name !== 'tv-rust');
  assert.deepEqual(new Set(ids), new Set(plugins.map((p) => 'tv-plugin-' + p.id)));
  for (const plugin of plugins) {
    assert.equal(plugin.version, packages.get('tv-plugin-' + plugin.id), plugin.id + ' 插件版本不一致');
  }
}

function packagePlugin(plugin, binaryPath) {
  const work = mkdtempSync(join(tmpdir(), 'tv-package-'));
  const files = [];
  function stage(file, bytes, mode) {
    const dest = join(work, file);
    mkdirSync(dirname(dest), { recursive: true });
    writeFileSync(dest, bytes, { mode });
    utimesSync(dest, 0, 0);
    files.push(file);
  }
  try {
    stage('plugin.json', JSON.stringify(plugin, null, 2) + '\n', 0o644);
    stage('LICENSE', readFileSync(join(root, 'LICENSE')), 0o644);
    for (const [target, entry] of Object.entries(plugin.entry)) {
      const file = binaryPath(target);
      const bytes = readFileSync(file);
      const matches = bytes.length >= 20 && (target in machTargets
        ? bytes.readUInt32LE(0) === 0xfeedfacf && bytes.readUInt32LE(4) === machTargets[target]
        : bytes.toString('hex', 0, 6) === '7f454c460201' && bytes.readUInt16LE(18) === targets[target]);
      assert(matches, '插件二进制架构不匹配 ' + file);
      stage(entry, bytes, 0o755);
    }
    // 只归档清单、许可证及明确列出的程序，避免附加 PAX、扩展属性和工作目录。
    const owner = process.platform === 'darwin' ? ['--uid', '0', '--gid', '0'] : ['--owner=0', '--group=0'];
    execFileSync('tar', ['--format=ustar', '--numeric-owner', ...owner, '-cf', 'plugin.tar', ...files], {
      cwd: work,
      env: { ...process.env, COPYFILE_DISABLE: '1' },
    });
    return gzipSync(readFileSync(join(work, 'plugin.tar')), { level: 9 });
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}

function packageLocal(plugins, binaries, output) {
  const platform = process.platform === 'darwin' ? 'macos' : process.platform;
  const arch = process.arch === 'x64' ? 'amd64' : process.arch;
  const target = platform + '-' + arch;
  assert(target in targets || target in machTargets, '不支持本机架构 ' + target);
  mkdirSync(output, { recursive: true });
  for (const plugin of plugins) {
    const name = 'tv-plugin-' + plugin.id;
    const entry = { [target]: 'bin/' + target + '/' + name };
    const archive = packagePlugin({ ...plugin, entry }, () => join(binaries, name));
    const file = join(output, [name, plugin.version, target].join('-') + '.tar.gz');
    writeFileSync(file, archive);
    console.log(file);
  }
}

function releaseURL(prefix) {
  const base = new URL(prefix.endsWith('/') ? prefix : prefix + '/');
  assert(['https:', 'http:'].includes(base.protocol) && !base.username && !base.password && !base.hash && !base.search,
    'Release 下载前缀无效');
  return base;
}

function packageLinux(plugins, binaries, output, prefix) {
  const base = prefix === undefined ? null : releaseURL(prefix);
  mkdirSync(output, { recursive: true });
  const index = { index: 1, plugins: [] };
  const sums = [];
  for (const plugin of plugins) {
    const { id, kind, name, description, version, protocol } = plugin;
    const archive = packagePlugin(plugin, (target) => join(binaries, target, 'tv-plugin-' + id));
    const file = 'tv-plugin-' + id + '-' + version + '.tar.gz';
    writeFileSync(join(output, file), archive);
    const digest = sha256(archive);
    sums.push(digest + '  ' + file);
    if (base) {
      const entry = { version, protocol, url: new URL(file, base).href, size: archive.length, sha256: digest };
      index.plugins.push({ id, kind, name, description, versions: [entry] });
    }
  }
  if (base) {
    const body = JSON.stringify(index, null, 2) + '\n';
    writeFileSync(join(output, 'index.json'), body);
    sums.push(sha256(body) + '  index.json');
  }
  writeFileSync(join(output, 'SHA256SUMS'), sums.join('\n') + '\n');
}

const args = process.argv.slice(2);
if (args.length === 1 && args[0] === '--check') {
  checkVersions(manifests());
} else if (args.length === 3 && args[0] === '--local') {
  packageLocal(manifests(), resolve(args[1]), resolve(args[2]));
} else if ((args.length === 2 || args.length === 3) && !args[0].startsWith('--')) {
  packageLinux(manifests(), resolve(args[0]), resolve(args[1]), args[2]);
} else {
  throw new Error('请传入 --check、--local <本机程序目录> <输出目录> 或 <双架构程序目录> <输出目录> [Release 下载前缀]');
}
