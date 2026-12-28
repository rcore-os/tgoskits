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
  const file = path.join(root, 'scripts', 'jenkins', 'checks', 'benchmarks', 'starry', 'qemu.toml');
  fs.mkdirSync(path.dirname(file), {recursive: true});
  fs.writeFileSync(file, content);
  return file;
}

test('the plugin parses manifest checks and exposes them as global data', async () => {
  const root = temporaryRoot('synthetic');
  try {
    writeManifest(
      root,
      `
[[check]]
id = "prepare"
phase = "starry_build"

[[check]]
id = "demo-qemu-bench"
performance_report = "demo"
name = "Demo QEMU bench"
command = "echo ok"

[[check.suite]]
kind = "starry-app-qemu"
arch = "x86_64"
cases = ["demo-bench"]

[[check]]
id = "demo-board-bench"
performance_report = true
name = "Demo board bench"
board = true
command = "echo ok"

[[check.suite]]
kind = "ktest-board"
package = "axvm"
test = "demo_perf"
board = "demo-board"
`,
    );

    const plugin = benchmarkPlugin({siteDir: path.join(root, 'docs')});
    assert.equal(plugin.name, 'tgoskits-benchmark');
    assert.deepEqual(plugin.getPathsToWatch(), [
      path.join(root, 'scripts', 'jenkins', 'checks', 'benchmarks', '**', '*.toml'),
    ]);

    const content = plugin.loadContent();
    assert.deepEqual(content, {
      checks: [
        {
          id: 'demo-qemu-bench',
          name: 'Demo QEMU bench',
          group: 'Starry Apps',
          runner: 'linux',
          suites: [{kind: 'starry-app-qemu', arch: 'x86_64', cases: ['demo-bench']}],
        },
        {
          id: 'demo-board-bench',
          name: 'Demo board bench',
          group: 'Starry Apps',
          runner: 'board',
          suites: [{kind: 'ktest-board', package: 'axvm', test: 'demo_perf', board: 'demo-board'}],
        },
      ],
    });

    const published = [];
    await plugin.contentLoaded({content, actions: {setGlobalData: (data) => published.push(data)}});
    assert.deepEqual(published, [content]);
  } finally {
    fs.rmSync(root, {recursive: true, force: true});
  }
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
    writeManifest(root, '# Disabled template');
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
  // The page only lists active jobs. Validate paused boards in a disposable catalog too.
  const root = temporaryRoot('catalog');
  const dir = path.join('scripts', 'jenkins', 'checks', 'benchmarks');
  let checks;
  try {
    fs.cpSync(path.join(repositoryRoot, dir), path.join(root, dir), {recursive: true});
    for (const group of fs.readdirSync(path.join(root, dir))) {
      const file = path.join(root, dir, group, 'boards.toml');
      if (fs.existsSync(file)) {
        fs.writeFileSync(file, fs.readFileSync(file, 'utf8').replace(/^# ?/gm, ''));
      }
    }
    ({checks} = benchmarkPlugin({siteDir: path.join(root, 'docs')}).loadContent());
  } finally {
    fs.rmSync(root, {recursive: true, force: true});
  }

  for (const [caseId, definition] of Object.entries(CASES)) {
    const matched = matchChecks(definition.suite, checks);
    if (definition.disabled) {
      assert.equal(matched.length, 0, `${caseId} is marked disabled but the manifest registers it`);
    } else if (definition.suite) {
      assert.ok(matched.length > 0, `${caseId} has no Jenkins benchmark check`);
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
