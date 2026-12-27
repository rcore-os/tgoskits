ARG BASE_IMAGE=tgoskits-ci:base
FROM ${BASE_IMAGE}
ARG GUEST_ARCH
COPY container/starry/${GUEST_ARCH}.toml /opt/starry/images.toml
COPY container/starry/packages.sh container/starry/prepare.sh /tmp/
RUN bash /tmp/prepare.sh "${GUEST_ARCH}"
ENV TGOS_PREBUILT_ASSETS_DIR=/opt/starry
