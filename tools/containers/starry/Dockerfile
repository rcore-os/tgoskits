ARG BASE_IMAGE=tgoskits-ci:starry-deps
FROM ${BASE_IMAGE}
ARG GUEST_ARCH
COPY tools/containers/starry/${GUEST_ARCH}.toml /opt/starry/images.toml
COPY tools/containers/starry/packages.sh tools/containers/starry/prepare.sh /tmp/
RUN bash /tmp/prepare.sh "${GUEST_ARCH}"
ENV TGOS_PREBUILT_ASSETS_DIR=/opt/starry
