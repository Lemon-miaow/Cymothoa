#!/usr/bin/env bash
set -euo pipefail

if [ ! -x /opt/QQ/qq ]; then
  host_arch="$(dpkg --print-architecture)"
  case "$host_arch" in
    amd64) default_sha256=7de03862327abbd16da27130413698c9517782b27194afc593bc3abf9b55f9ac ;;
    arm64) default_sha256=5f93ea62347dd772c7be4115413c95d2a60d189f3dd81bc194834bd4d7343cf2 ;;
    *) echo "no verified host package for ${host_arch}" >&2; exit 1 ;;
  esac
  : "${HOST_PKG_URL:=https://qqdl.gtimg.cn/qqfile/QQNT/9.9.37/beta/816b3c79/linuxqq_3.2.35-54395_${host_arch}.deb}"
  : "${HOST_PKG_SHA256:=${default_sha256}}"
  tmp_deb="$(mktemp /tmp/host_pkg.XXXXXX.deb)"
  trap 'rm -f "$tmp_deb"' EXIT
  curl --proto '=https' --tlsv1.2 -fsSL "$HOST_PKG_URL" -o "$tmp_deb"
  echo "${HOST_PKG_SHA256}  ${tmp_deb}" | sha256sum -c -
  apt-get update && apt-get install -y --no-install-recommends "$tmp_deb"
  rm -f "$tmp_deb"
  trap - EXIT
fi

if [ "$(id -u)" -eq 0 ]; then
  mkdir -p /var/lib/cymothoa
  if [ ! -f /var/lib/cymothoa/config.toml ]; then
    install -m 600 /etc/cymothoa/config.toml /var/lib/cymothoa/config.toml
  fi
  chown -R desktop:desktop /var/lib/cymothoa
  chmod 700 /var/lib/cymothoa
  chown desktop:desktop /home/desktop
  exec su -s /bin/bash desktop -c 'exec /usr/local/bin/entrypoint.sh'
fi

export XAUTHORITY="${HOME:?HOME must be set}/.Xauthority"
xauth -q -f "$XAUTHORITY" add :99 . "$(od -An -N16 -tx1 /dev/urandom | tr -d '[:space:]')"
Xvfb :99 -auth "$XAUTHORITY" -screen 0 1280x800x24 -nolisten tcp >/dev/null 2>&1 &
for _ in $(seq 1 30); do
  [ -S /tmp/.X11-unix/X99 ] && break
  sleep 0.2
done
DISPLAY=:99 openbox >/dev/null 2>&1 &
exec /usr/local/bin/cymothoa supervisor --config /var/lib/cymothoa/config.toml
