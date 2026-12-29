ARG BASE_IMAGE=ghcr.io/rcore-os/tgoskits-container:latest
FROM ${BASE_IMAGE}

ARG VERUS_TOOLCHAIN=1.100.1
RUN rustup toolchain install --profile minimal --no-self-update "${VERUS_TOOLCHAIN}"

ARG VERUS_VERSION=0.2026.12.20.7c69201
RUN set -eux; \
    curl -fsSL -o /tmp/verus.zip "https://github.com/verus-lang/verus/releases/download/release/${VERUS_VERSION}/verus-${VERUS_VERSION}-x86-linux.zip"; \
    echo 'eadaef1792343e7bb8c220d63411d228d898085f5a66bca79e15754cf443b365  /tmp/verus.zip' | sha256sum -c -; \
    mkdir -p /opt/verification/verus; \
    unzip -q /tmp/verus.zip -d /tmp/verus; \
    mv /tmp/verus/verus-x86-linux "/opt/verification/verus/${VERUS_VERSION}"; \
    rm -rf /tmp/verus.zip /tmp/verus

ENV VERUS_VERSION=${VERUS_VERSION} \
    PATH=/opt/verification/verus/${VERUS_VERSION}:${PATH}

COPY tools/containers/formal-verification/check-env.sh /usr/local/lib/tgoskits/formal-verification/check-env.sh
RUN bash /usr/local/lib/tgoskits/formal-verification/check-env.sh
