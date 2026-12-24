# ESP32-S31 ES8311 core

This crate is the board-independent part of the Stage 4 audio proposal. It
keeps the ES8311 register transaction contract and the fixed 16 kHz mono
`S16_LE` geometry in a small `no_std` package with host-side tests.

The platform adapter is intentionally out of scope. A follow-up PR will bind
the core to ESP32-S31 I2C, I2S, and GDMA resources through the repository's
`rdif-audio` path after the RV32 foundation is reviewed. This crate does not
register `/dev/s31pcm`, add procfs diagnostics, alter network buffers, or carry
the local voice-assistant gateway.

Run `cargo test -p esp32s31-es8311` from a tgoskits checkout.
