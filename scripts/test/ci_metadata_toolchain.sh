# Source this in jobs that only need Cargo metadata. An explicit toolchain
# prevents rustup from installing the repository's cross targets and tools.
RUSTUP_TOOLCHAIN="$(python3 -c 'import tomllib; print(tomllib.load(open("rust-toolchain.toml", "rb"))["toolchain"]["channel"])')"
export RUSTUP_TOOLCHAIN
rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --no-self-update
