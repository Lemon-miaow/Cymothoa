ARG TARGETARCH

FROM scratch AS dist-amd64
COPY target/x86_64-unknown-linux-musl/release/cymothoa loaders/build/x86_64/audit_register.so /

FROM scratch AS dist-arm64
COPY target/aarch64-unknown-linux-musl/release/cymothoa loaders/build/aarch64/audit_register.so /

FROM dist-${TARGETARCH} AS dist
COPY loaders/build/watch/bridge.dex /watch/
COPY loaders/build/watch/x86/jvmti_attach.so /watch/x86/
COPY loaders/build/watch/armeabi-v7a/jvmti_attach.so /watch/armeabi-v7a/

FROM debian:trixie-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    adb ca-certificates curl dbus-x11 ffmpeg fonts-wqy-microhei imagemagick openbox procps tini xauth xdotool xvfb \
    libasound2t64 libatk-bridge2.0-0 libdrm2 libgbm1 libgtk-3-0 libnss3 libxss1 libxtst6 \
    && rm -rf /var/lib/apt/lists/* /etc/machine-id \
    && ln -sf /etc/machine-id /var/lib/dbus/machine-id \
    && useradd -m -s /bin/bash desktop \
    && mkdir -p /var/lib/cymothoa /etc/cymothoa /srv/share \
    && chown -R desktop:desktop /var/lib/cymothoa

COPY --from=dist /cymothoa /usr/local/bin/cymothoa
COPY --from=dist /audit_register.so /usr/lib/cymothoa/loaders/audit_register.so
COPY --from=dist /watch /usr/lib/cymothoa/watch
COPY deploy/docker/config.toml deploy/docker/config.watch.toml /etc/cymothoa/
COPY deploy/docker/entrypoint.sh /usr/local/bin/entrypoint.sh
COPY THIRD-PARTY-NOTICES /usr/share/doc/cymothoa/THIRD-PARTY-NOTICES
RUN chmod 755 /usr/local/bin/cymothoa /usr/lib/cymothoa/loaders/audit_register.so /usr/local/bin/entrypoint.sh \
    && find /usr/lib/cymothoa/watch -type d -exec chmod 755 {} + \
    && find /usr/lib/cymothoa/watch -type f -exec chmod 644 {} + \
    && chmod 644 /etc/cymothoa/config.toml /etc/cymothoa/config.watch.toml /usr/share/doc/cymothoa/THIRD-PARTY-NOTICES

ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/entrypoint.sh"]
