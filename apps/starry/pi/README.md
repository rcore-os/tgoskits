# Starry Pi (`@mariozechner/pi-coding-agent`)

StarryOS integration and verification app for the Pi coding agent CLI (`@mariozechner/pi-coding-agent` v0.73.1) running on Alpine musl + Node.js 24.

## Verification Levels

- **Level 1 (`L1`)**: Offline runtime and CLI smoke test (`/usr/bin/pi-offline-smoke.sh`). Verifies `node`, `pi --version`, `pi --help`, `bash --version`, `rg --version`, and `git --version`, emitting `STARRY_PI_L1_PASSED`.
- **Level 2 (`L2`)**: Non-interactive single-task execution (`pi-runner l2`) against an in-guest loopback Mock Anthropic API (`~/.pi/agent/models.json`): `write` -> `bash` (`node hello.js`) -> `end_turn`, emitting `STARRY_PI_L2_PASSED`.
- **Level 3 (`L3`)**: Interactive PTY TUI multi-turn session (`pi-runner l3`) via `starry-harness-terminal`: initial render -> Turn 1 -> `TIOCSWINSZ`/`SIGWINCH` resize -> Turn 2 history check -> `/quit`, emitting `STARRY_PI_L3_PASSED`.
- **Level 4 (`L4`)**: Functional feature suite (`pi-runner l4`) exercising `write` -> `edit` -> `read` -> `rg` code search -> `git init && git status`, emitting `STARRY_PI_L4_PASSED`.

## Running in QEMU (StarryOS)

```bash
cargo xtask starry app qemu -t pi --arch x86_64
```

Optional offline npm cache: set `PI_NPM_CACHE=/path/to/npm-cache` before invoking `cargo xtask`.

## Running on Linux (Baseline Comparison)

Ensure `node` (>= 20.6), `pi` (`@mariozechner/pi-coding-agent`), `rg`, and `git` are in `PATH` (or pass `--pi-bin /path/to/pi`):

```bash
cargo run --manifest-path apps/starry/pi/runner/Cargo.toml -- l2
cargo run --manifest-path apps/starry/pi/runner/Cargo.toml -- l3
cargo run --manifest-path apps/starry/pi/runner/Cargo.toml -- l4
```
