#!/usr/bin/env bash
set -euo pipefail

host_kind="${CYMOTHOA_HOST:-desktop}"
case "$host_kind" in
  desktop) config_template=/etc/cymothoa/config.toml ;;
  watch) config_template=/etc/cymothoa/config.watch.toml ;;
  *) echo "CYMOTHOA_HOST must be desktop or watch, got ${host_kind}" >&2; exit 1 ;;
esac

config_value() {
  awk -v section="[$2]" -v key="$3" '
    /^[[:space:]]*\[/ { header = $0; gsub(/[[:space:]]|#.*/, "", header); in_section = (header == section); next }
    in_section {
      name = $0; sub(/=.*/, "", name); gsub(/[[:space:]]/, "", name)
      if (name != key) next
      sub(/^[^=]*=[[:space:]]*/, ""); sub(/[[:space:]]*(#.*)?$/, ""); gsub(/"/, ""); print; exit
    }
  ' "$1"
}

ensure_config_matches_host() {
  local configured
  configured="$(config_value "$1" host kind)"
  if [ "${configured:-desktop}" != "$host_kind" ]; then
    echo "$1 is for a ${configured:-desktop} host but CYMOTHOA_HOST=${host_kind}; use a separate data directory" >&2
    exit 1
  fi
}

install_desktop_host() {
  [ -x /opt/QQ/qq ] && return 0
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
}

fetch_watch_package() {
  local apk="$1"
  if [ -z "$apk" ] || [ -f "$apk" ]; then
    return 0
  fi
  : "${WATCH_APK_URL:=https://bbs.hiwear.net/resources/2594/version/2852/download}"
  tmp_apk="$(mktemp "${apk%/*}/.client.XXXXXX")"
  trap 'rm -f "$tmp_apk"' EXIT
  if ! curl --proto '=https' --tlsv1.2 -fsSL --retry 6 "$WATCH_APK_URL" -o "$tmp_apk" \
    || ! /usr/local/bin/cymothoa check-package --config /var/lib/cymothoa/config.toml "$tmp_apk"; then
    echo "could not download an official watch client from ${WATCH_APK_URL}; place one at ${apk} or set WATCH_APK_URL" >&2
    exit 1
  fi
  chmod 644 "$tmp_apk"
  mv "$tmp_apk" "$apk"
  trap - EXIT
}

start_display() {
  export XAUTHORITY="${HOME:?HOME must be set}/.Xauthority"
  xauth -q -f "$XAUTHORITY" add :99 . "$(od -An -N16 -tx1 /dev/urandom | tr -d '[:space:]')"
  Xvfb :99 -auth "$XAUTHORITY" -screen 0 1280x800x24 -nolisten tcp >/dev/null 2>&1 &
  for _ in $(seq 1 30); do
    [ -S /tmp/.X11-unix/X99 ] && break
    sleep 0.2
  done
  DISPLAY=:99 openbox >/dev/null 2>&1 &
}

if [ "$(id -u)" -eq 0 ]; then
  if [ -f /var/lib/cymothoa/config.toml ]; then
    ensure_config_matches_host /var/lib/cymothoa/config.toml
  fi
  if [ "$host_kind" = desktop ]; then
    install_desktop_host
  fi
  mkdir -p /var/lib/cymothoa /srv/share
  if [ ! -f /var/lib/cymothoa/config.toml ]; then
    install -m 600 "$config_template" /var/lib/cymothoa/config.toml
  fi
  if [ "$host_kind" = watch ]; then
    fetch_watch_package "$(config_value /var/lib/cymothoa/config.toml watch apk_path)"
  fi
  chown -R desktop:desktop /var/lib/cymothoa
  chmod 700 /var/lib/cymothoa
  chown desktop:desktop /home/desktop /srv/share
  chmod 711 /srv/share
  exec su -s /bin/bash desktop -c "CYMOTHOA_HOST=${host_kind} exec /usr/local/bin/entrypoint.sh"
fi

if [ "$host_kind" = desktop ]; then
  start_display
fi
exec /usr/local/bin/cymothoa supervisor --config /var/lib/cymothoa/config.toml
