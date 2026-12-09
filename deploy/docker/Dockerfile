ARG TARGETARCH

FROM scratch AS dist-amd64
COPY target/x86_64-unknown-linux-musl/release/cymothoa loaders/build/x86_64/audit_register.so /

FROM scratch AS dist-arm64
COPY target/aarch64-unknown-linux-musl/release/cymothoa loaders/build/aarch64/audit_register.so /

FROM dist-${TARGETARCH} AS dist

FROM debian:trixie-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl dbus-x11 ffmpeg fonts-wqy-microhei imagemagick openbox xauth xdotool xvfb \
    libasound2t64 libatk-bridge2.0-0 libdrm2 libgbm1 libgtk-3-0 libnss3 libxss1 libxtst6 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -s /bin/bash desktop \
    && mkdir -p /var/lib/cymothoa /etc/cymothoa \
    && chown -R desktop:desktop /var/lib/cymothoa

COPY --from=dist /cymothoa /usr/local/bin/cymothoa
COPY --from=dist /audit_register.so /usr/lib/cymothoa/loaders/audit_register.so
COPY deploy/docker/config.toml /etc/cymothoa/config.toml
COPY deploy/docker/entrypoint.sh /usr/local/bin/entrypoint.sh
COPY THIRD-PARTY-NOTICES /usr/share/doc/cymothoa/THIRD-PARTY-NOTICES
RUN chmod 755 /usr/local/bin/cymothoa /usr/lib/cymothoa/loaders/audit_register.so /usr/local/bin/entrypoint.sh \
    && chmod 644 /etc/cymothoa/config.toml /usr/share/doc/cymothoa/THIRD-PARTY-NOTICES

ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
