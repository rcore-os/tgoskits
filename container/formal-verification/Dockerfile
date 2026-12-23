ARG BASE_IMAGE=ghcr.io/rcore-os/tgoskits-container:latest
FROM ${BASE_IMAGE}

ARG KANI_TOOLCHAIN=nightly-2026-08-21
ARG VERUS_TOOLCHAIN=1.100.1
RUN rustup toolchain install --profile minimal --no-self-update "${KANI_TOOLCHAIN}" "${VERUS_TOOLCHAIN}"

ARG KANI_VERSION=0.68.0
RUN set -eux; \
    curl -fsSL -o /tmp/kani.tar.gz "https://github.com/model-checking/kani/releases/download/kani-${KANI_VERSION}/kani-${KANI_VERSION}-x86_64-unknown-linux-gnu.tar.gz"; \
    echo '32e2b484d73ede0bbf64a2cf0879c4259422497d8aec4ee67d448de9ae7843d3  /tmp/kani.tar.gz' | sha256sum -c -; \
    mkdir -p /opt/verification; \
    tar -xzf /tmp/kani.tar.gz -C /opt/verification; \
    mv "/opt/verification/kani-${KANI_VERSION}" /opt/verification/kani; \
    ln -s "$(rustup run "${KANI_TOOLCHAIN}" rustc --print sysroot)" /opt/verification/kani/toolchain; \
    ln -s kani-driver /opt/verification/kani/bin/cargo-kani; \
    rm /tmp/kani.tar.gz

ARG VERUS_VERSION=0.2026.12.20.7c69201
RUN set -eux; \
    curl -fsSL -o /tmp/verus.zip "https://github.com/verus-lang/verus/releases/download/release/${VERUS_VERSION}/verus-${VERUS_VERSION}-x86-linux.zip"; \
    echo 'eadaef1792343e7bb8c220d63411d228d898085f5a66bca79e15754cf443b365  /tmp/verus.zip' | sha256sum -c -; \
    mkdir -p /opt/verification/verus; \
    unzip -q /tmp/verus.zip -d /tmp/verus; \
    mv /tmp/verus/verus-x86-linux "/opt/verification/verus/${VERUS_VERSION}"; \
    rm -rf /tmp/verus.zip /tmp/verus

ENV KANI_VERSION=${KANI_VERSION} \
    VERUS_VERSION=${VERUS_VERSION} \
    PATH=/opt/verification/kani/bin:/opt/verification/verus/${VERUS_VERSION}:${PATH}

COPY container/formal-verification/check-env.sh /usr/local/lib/tgoskits/formal-verification/check-env.sh
RUN bash /usr/local/lib/tgoskits/formal-verification/check-env.sh
