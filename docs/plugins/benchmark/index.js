const fs = require('node:fs');
const path = require('node:path');
const {parse} = require('smol-toml');

const DIRECTORY = path.join('scripts', 'jenkins', 'checks', 'benchmarks');
const GROUPS = {arceos: 'ArceOS', axvisor: 'AxVisor', starry: 'Starry Apps'};

function manifestFiles(directory, prefix = '') {
  return fs.readdirSync(path.join(directory, prefix), {withFileTypes: true}).flatMap((entry) => {
    const file = path.join(prefix, entry.name);
    if (entry.isDirectory()) return manifestFiles(directory, file);
    return entry.isFile() && file.endsWith('.toml') ? [file] : [];
  });
}

function readChecks(root) {
  const directory = path.join(root, DIRECTORY);
  const files = fs.existsSync(directory) ? manifestFiles(directory).sort() : [];
  if (!files.length) throw new Error(`benchmark manifest not found: ${directory}`);
  return files.flatMap((file) => {
    const group = GROUPS[file.split(path.sep)[0]];
    if (!group) throw new Error(`unknown benchmark group: ${file}`);
    const manifest = parse(fs.readFileSync(path.join(directory, file), 'utf8'));
    return (manifest.check ?? []).filter((check) => check.performance_report).map((check) => ({
      id: check.id,
      name: check.name,
      group,
      runner: path.basename(file) === 'boards.toml' || check.board ? 'board' : 'linux',
      suites: check.suite ?? [],
    }));
  });
}

module.exports = function benchmarkPlugin(context) {
  const root = path.resolve(context.siteDir, '..');
  return {
    name: 'tgoskits-benchmark',
    getPathsToWatch() {
      return [path.join(root, DIRECTORY, '**', '*.toml')];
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
