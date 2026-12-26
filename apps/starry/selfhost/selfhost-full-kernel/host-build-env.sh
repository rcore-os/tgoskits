#!/bin/sh

# Link host artifacts dynamically for dlopen without touching Cargo configuration.
configure_host_build() {
    export CARGO_UNSTABLE_HOST_CONFIG=true
    export CARGO_UNSTABLE_TARGET_APPLIES_TO_HOST=true
    export CARGO_HOST_RUSTFLAGS="-C target-feature=-crt-static"
}
