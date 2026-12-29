const fs = require('node:fs');
const path = require('node:path');
const {parse} = require('smol-toml');

const MANIFEST = path.join('.github', 'ci', 'checks', 'benchmarks.toml');

/**
 * Read the performance checks from the shared CI manifest.
 *
 * The manifest is the single source of truth for which check runs which
 * benchmark on which architecture or board, so the page derives provenance
 * from it instead of keeping a second copy.
 */
function readChecks(root) {
  const file = path.join(root, MANIFEST);
  if (!fs.existsSync(file)) {
    throw new Error(`benchmark manifest not found: ${file}`);
  }
  const manifest = parse(fs.readFileSync(file, 'utf8'));
  const defaults = manifest.defaults ?? {};
  return (manifest.check ?? []).map((check) => ({
    id: check.id,
    name: check.name,
    group: check.group ?? defaults.group ?? manifest.group,
    runner: check.runner ?? defaults.runner ?? manifest.default_runner,
    suites: (check.suite ?? []).map((suite) => ({...suite})),
  }));
}

module.exports = function benchmarkPlugin(context) {
  const root = path.resolve(context.siteDir, '..');
  return {
    name: 'tgoskits-benchmark',
    getPathsToWatch() {
      return [path.join(root, MANIFEST)];
    },
    loadContent() {
      return {checks: readChecks(root)};
    },
    async contentLoaded({content, actions}) {
      actions.setGlobalData(content);
    },
    /**
     * Publish the page at the legacy directory URL too.
     *
     * The route is `/benchmark`, so the build writes `benchmark.html`. A
     * static host answers `/benchmark` with a redirect to `/benchmark/` and
     * serves `benchmark/index.html` there, so the page has to exist in both
     * places. A redirect stub cannot do that job: it would shadow the real
     * page and bounce `/benchmark` back and forth.
     */
    async postBuild({outDir}) {
      const page = path.join(outDir, 'benchmark.html');
      if (!fs.existsSync(page)) return;
      const directory = path.join(outDir, 'benchmark');
      fs.mkdirSync(directory, {recursive: true});
      fs.copyFileSync(page, path.join(directory, 'index.html'));
    },
  };
};
