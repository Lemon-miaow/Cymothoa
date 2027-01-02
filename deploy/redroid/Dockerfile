ARG TARGETARCH
ARG REDROID_IMAGE=redroid/redroid:11.0.0-latest@sha256:60b0810684be4578733a847be3314c50b70f73bc92405b5a627ebe9b633ebb5e

FROM debian:trixie-slim AS ndk-translation
ADD --checksum=sha256:1ea04512a7d028f3a81a803922afe5693ab859699161cb96db1f5beed0da5717 \
    https://raw.githubusercontent.com/remote-android/libndk_translation/2e103baac5504e8bbf0d23b907c1ec3f076726d9/libndk_translation-11.tar \
    /libndk_translation.tar
RUN mkdir /rootfs && tar --numeric-owner -xpf /libndk_translation.tar -C /rootfs

FROM ${REDROID_IMAGE} AS device-amd64
COPY --from=ndk-translation /rootfs/ /

FROM ${REDROID_IMAGE} AS device-arm64

FROM device-${TARGETARCH}
COPY --chmod=644 binder.rc /system/etc/init/binder.rc
