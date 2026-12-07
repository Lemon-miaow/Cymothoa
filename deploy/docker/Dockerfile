FROM debian:trixie-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl dbus-x11 openbox xauth xvfb \
    libasound2t64 libatk-bridge2.0-0 libdrm2 libgbm1 libgtk-3-0 libnss3 libxss1 libxtst6 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -s /bin/bash cymothoa \
    && mkdir -p /var/lib/cymothoa /etc/cymothoa \
    && chown -R cymothoa:cymothoa /var/lib/cymothoa

COPY target/x86_64-unknown-linux-musl/release/cymothoa /usr/local/bin/cymothoa
COPY loaders/build/audit_register.so /usr/lib/cymothoa/loaders/audit_register.so
COPY deploy/docker/entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod 755 /usr/local/bin/cymothoa /usr/lib/cymothoa/loaders/audit_register.so /usr/local/bin/entrypoint.sh

ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
