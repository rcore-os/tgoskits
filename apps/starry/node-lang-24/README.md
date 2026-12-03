# Starry node-lang-24 App — Node.js 24 language + stdlib carpet

This app runs the same Node.js language and core-API carpet as
[node-lang](../node-lang/README.md), but it provisions **Node 24** from Alpine
v3.23 instead of the Node 22 pinned by `node-lang`. The carpet sources and the
on-target runner are shared through `NODE_LANG_ASSETS_DIR`, so the 367-check
suite is not duplicated.

## Run

```bash
cargo xtask starry app qemu -t node-lang-24 --arch riscv64
```

The success criterion is the same as `node-lang`: `run_node_carpet.sh` prints
`TEST PASSED` iff `node-carpet.js` printed `NODE_CARPET_OK` with zero failures.

## Why a sibling app

`node-lang` pins Alpine v3.22 / Node 22 so its evidence stays reproducible.
Many newer AI coding harnesses require Node.js >= 24.9, so this variant keeps a
Node 24 run available without changing what `node-lang` provisions. Both apps
run the same carpet, which is version-gated for newer Node majors.
