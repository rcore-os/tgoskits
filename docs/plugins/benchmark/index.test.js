const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {test} = require('node:test');
const benchmarkPlugin = require('./index');

const repositoryRoot = path.resolve(__dirname, '..', '..', '..');

function temporaryRoot(name) {
  const root = path.join(os.tmpdir(), `tgoskits-benchmark-${process.pid}-${name}`);
  fs.mkdirSync(root, {recursive: true});
  return root;
}

function writeManifest(root, content) {
  const file = path.join(root, '.github', 'ci', 'checks', 'benchmarks.toml');
  fs.mkdirSync(path.dirname(file), {recursive: true});
  fs.writeFileSync(file, content);
  return file;
}

test('the plugin exposes the manifest checks as global data', async () => {
  const plugin = benchmarkPlugin({siteDir: path.join(repositoryRoot, 'docs')});
  assert.equal(plugin.name, 'tgoskits-benchmark');
  assert.deepEqual(plugin.getPathsToWatch(), [
    path.join(repositoryRoot, '.github', 'ci', 'checks', 'benchmarks.toml'),
  ]);

  const content = plugin.loadContent();
  assert.ok(content.checks.length >= 13, 'the manifest registers the performance checks');
  const blockIo = content.checks.find((check) => check.id === 'starry-performance-block-io-x86-64');
  assert.deepEqual(blockIo, {
    id: 'starry-performance-block-io-x86-64',
    name: 'Starry performance · block I/O',
    group: 'Starry Apps',
    runner: 'qcs',
    suites: [{kind: 'starry-app-qemu', arch: 'x86_64', cases: ['block-io-bench']}],
  });
  const vcpu = content.checks.find((check) => check.id.endsWith('-vcpu-perf'));
  assert.equal(vcpu.runner, 'board');
  assert.equal(vcpu.suites[0].test, 'vcpu_perf');

  const published = [];
  await plugin.contentLoaded({content, actions: {setGlobalData: (data) => published.push(data)}});
  assert.deepEqual(published, [content]);
});

test('a missing manifest fails the build instead of hiding provenance', () => {
  const root = temporaryRoot('missing');
  try {
    assert.throws(
      () => benchmarkPlugin({siteDir: path.join(root, 'docs')}).loadContent(),
      /benchmark manifest not found/,
    );
  } finally {
    fs.rmSync(root, {recursive: true, force: true});
  }
});

test('a manifest without checks loads an empty list', () => {
  const root = temporaryRoot('empty');
  try {
    writeManifest(root, 'schema_version = 3\nphase = "benchmark"\n');
    assert.deepEqual(benchmarkPlugin({siteDir: path.join(root, 'docs')}).loadContent(), {checks: []});
  } finally {
    fs.rmSync(root, {recursive: true, force: true});
  }
});

test('postBuild publishes the page at the legacy directory URL', async () => {
  const root = temporaryRoot('post-build');
  try {
    const outDir = path.join(root, 'build');
    fs.mkdirSync(outDir, {recursive: true});
    fs.writeFileSync(path.join(outDir, 'benchmark.html'), '<html>page</html>');

    await benchmarkPlugin({siteDir: path.join(root, 'docs')}).postBuild({outDir});

    assert.equal(
      fs.readFileSync(path.join(outDir, 'benchmark', 'index.html'), 'utf8'),
      '<html>page</html>',
    );
  } finally {
    fs.rmSync(root, {recursive: true, force: true});
  }
});

test('postBuild leaves a build without the benchmark page alone', async () => {
  const root = temporaryRoot('post-build-missing');
  try {
    const outDir = path.join(root, 'build');
    fs.mkdirSync(outDir, {recursive: true});

    await benchmarkPlugin({siteDir: path.join(root, 'docs')}).postBuild({outDir});

    assert.equal(fs.existsSync(path.join(outDir, 'benchmark', 'index.html')), false);
  } finally {
    fs.rmSync(root, {recursive: true, force: true});
  }
});

test('the case catalog stays in sync with the manifest and the repository', async () => {
  const {CASES, matchChecks} = await import('../../src/lib/benchmark/catalog.js');
  const {checks} = benchmarkPlugin({siteDir: path.join(repositoryRoot, 'docs')}).loadContent();

  for (const [caseId, definition] of Object.entries(CASES)) {
    const matched = matchChecks(definition.suite, checks);
    if (definition.disabled) {
      assert.equal(matched.length, 0, `${caseId} is marked disabled but the manifest registers it`);
    } else if (definition.suite) {
      assert.ok(matched.length > 0, `${caseId} has no check in benchmarks.toml`);
    }
    if (definition.source) {
      assert.ok(
        fs.existsSync(path.join(repositoryRoot, definition.source)),
        `${caseId} points at a missing directory: ${definition.source}`,
      );
    }
  }

  for (const check of checks) {
    for (const suite of check.suites) {
      const covered = Object.entries(CASES).some(([, definition]) =>
        matchChecks(definition.suite, [{...check, suites: [suite]}]).length > 0,
      );
      assert.ok(covered, `${check.id} (${suite.kind}) is not described by any catalog case`);
    }
  }
});
