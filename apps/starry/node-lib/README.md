# node-lib — Node.js library carpet

Industrial-grade, on-target test of a set of common Node.js libraries, run by **Node.js 22**
(Alpine v3.22 LTS, default) or **Node.js 24 LTS** (Alpine v3.23, via `NODE_LIB_NODE_MAJOR=24`)
on StarryOS across all four architectures (x86_64 / aarch64 / riscv64 / loongarch64). The Node
patch level is not pinned — `prebuild.sh` resolves the current `nodejs` package from the
selected Alpine branch (e.g. `v22.23.0` on v3.22, `v24.24.0` on v3.23). On target, `run-nlib.sh`
probes V8 JIT at startup and automatically falls back to `--jitless` if needed.

Each module is a self-contained carpet that exercises one library's public API surface
(hundreds of exact-value assertions; CSS preprocessors and JS transforms are compared against
exact golden output computed from each library's documented behaviour at its pinned version —
the library versions are locked by `assets/package-lock.json`). A
module prints an anchored `*_DONE` marker only when its internal fail count is zero;
`run-nlib.sh` runs every module and emits `TEST PASSED` after all seven pass and its
temporary output directory has been removed.

## Run

```
cargo xtask starry app qemu -t node-lib --arch x86_64
cargo xtask starry app qemu -t node-lib --arch aarch64
cargo xtask starry app qemu -t node-lib --arch riscv64
cargo xtask starry app qemu -t node-lib --arch loongarch64
NODE_LIB_NODE_MAJOR=24 cargo xtask starry app qemu -t node-lib --arch x86_64
```

`prebuild.sh` `apk add`s the musl-native Node.js 22 (default, Alpine v3.22) or Node.js 24
(when `NODE_LIB_NODE_MAJOR=24`, Alpine v3.23) + npm runtime into the per-app rootfs `/usr`
(probing the staged binary via its musl loader on same-arch hosts or `--jitless` under
`qemu-user` on cross-arch hosts), then runs `npm ci --omit=optional` from the committed
`assets/package.json` + `assets/package-lock.json` to provision the library `node_modules`
into `/root/nlib` (nothing binary is committed — the dependency closure is fetched from the
npm registry at build time and injected into the overlay). A developer with a local npm cache
can point `NLIB_NPM_CACHE` or `NODE_DL_ROOT` at it (`--prefer-offline`, falls back to the
network on a miss); optional offline apk fallback uses `NODE_APK_CACHE/<arch>-node<major>`
(with legacy `<arch>/` fallback kept for Node 22).

## Linux baseline

On Linux with Node.js 22 and npm installed, use the same lockfile, test sources,
and runner as the StarryOS app. Run these commands from the app directory.

```sh
(
  set -e
  test_dir=$(mktemp -d)
  trap 'rm -r -- "$test_dir"' EXIT
  trap 'exit 1' HUP INT TERM
  cp assets/package.json assets/package-lock.json "$test_dir/"
  cp -R programs/carpets "$test_dir/"
  npm --prefix "$test_dir" ci --omit=optional --no-audit --no-fund
  NODE_LIB_DIR="$test_dir" NODE_LIB_NODE="$(command -v node)" sh programs/run-nlib.sh
)
```

A module passes when Node exits successfully and emits its exact `*_DONE` line.
The example removes its test directory on exit, including when `npm ci` or the runner fails.

## Coverage

| module | library | dimension | marker |
|:--|:--|:--|:--|
| less | less 4.2.2 | render API + variables / arithmetic / nesting / mixins / guards / extend / maps / @import / functions / plugins → byte-exact CSS | `LESS_DONE` |
| stylus | stylus 0.64.0 | render + JS `define`/`set` API / mixins / conditionals / iteration / hashes / built-ins / @extend → byte-exact CSS | `STYLUS_DONE` |
| scss | sass 1.83.4 (Dart Sass) | compileString/compile + @mixin/@function / control flow / `sass:*` modules / @use / @extend / maps → exact CSS | `SCSS_DONE` |
| babel | @babel/core 7.26.0 | transformSync + preset-typescript (TS strip) + preset-react (JSX) + custom plugins / parse / AST round-trip | `BABEL_DONE` |
| terser | terser 5.37.0 | minify + mangle / compress / format / sourceMap / nameCache options → exact minified output | `TERSER_DONE` |
| eslint | eslint 9.18.0 | `Linter`/`ESLint` flat-config lint: exact diagnostics (ruleId / messageId / line / col / severity) + `verifyAndFix` | `ESLINT_DONE` |
| cjsesm | Node ESM/CJS | CommonJS↔ESM interop: require / dynamic import / data: URL / createRequire / circular resolution → exact values | `CJSESM_DONE` |

The carpet sources live in `programs/carpets/`; the libraries are declared in
`assets/package.json` + `assets/package-lock.json` and provisioned by `prebuild.sh`'s
`npm ci` (the `node_modules` closure is not committed to the source tree).
