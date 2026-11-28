#!/usr/bin/env bash
# Uninstall airdropd (system service, firewall rules, and desktop tray files).
#
#   sudo tools/uninstall.sh [USER] [--purge]
#
# Pass --purge to also remove /etc/airdropd and USER's ~/.config/airdropd.
set -euo pipefail

[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 2; }

user=""
purge=0
for arg in "$@"; do
  case "$arg" in
    --purge) purge=1 ;;
    -h|--help)
      echo "usage: sudo $0 [USER] [--purge]"
      exit 0
      ;;
    *)
      if [ -z "$user" ]; then
        user=$arg
      else
        echo "unexpected argument: $arg" >&2
        exit 2
      fi
      ;;
  esac
done

user=${user:-${SUDO_USER:-}}
if [ -n "$user" ] && ! id "$user" >/dev/null 2>&1; then
  echo "no such user: $user" >&2
  exit 2
fi

for unit in airdropd.service airdrop-receiver.service; do
  systemctl disable --now "$unit" >/dev/null 2>&1 || true
  rm -f "/etc/systemd/system/$unit"
done
rm -f /etc/polkit-1/rules.d/50-airdropd.rules /etc/polkit-1/rules.d/50-airdrop-receiver.rules
rm -f /etc/NetworkManager/conf.d/99-airdropd-unmanaged.conf /etc/NetworkManager/conf.d/99-airdrop-unmanaged.conf
rm -rf /usr/local/libexec/airdropd /usr/local/libexec/airdrop-linux
systemctl daemon-reload
nmcli general reload conf >/dev/null 2>&1 || true

if command -v ufw >/dev/null 2>&1; then
  ufw --force delete allow in on awdl0 to any port 8771 proto tcp >/dev/null 2>&1 || true
  ufw --force delete allow in on awdl0 to any port 5353 proto udp >/dev/null 2>&1 || true
fi
if command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
  for zone in airdropd airdrop; do
    if firewall-cmd --permanent --get-zones | grep -qw "$zone"; then
      firewall-cmd --permanent --delete-zone="$zone" >/dev/null 2>&1 || true
    fi
  done
  firewall-cmd --reload >/dev/null 2>&1 || true
fi

if [ "$purge" = 1 ]; then
  rm -rf /etc/airdropd /etc/airdrop-linux
fi

if [ -n "$user" ]; then
  home=$(getent passwd "$user" | cut -d: -f6)
  rm -rf "$home/.local/lib/airdropd" "$home/.local/lib/airdrop-linux"
  rm -f "$home/.local/bin/airdropd-tray" "$home/.local/bin/airdrop-tray"
  rm -f "$home/.local/share/applications/airdropd.desktop"
  rm -f "$home/.local/share/icons/hicolor/scalable/apps/airdropd.svg" \
        "$home/.local/share/icons/hicolor/scalable/status/airdropd-active-symbolic.svg" \
        "$home/.local/share/icons/hicolor/scalable/status/airdropd-off-symbolic.svg"
  rm -f "$home/.config/autostart/airdropd-tray.desktop" \
        "$home/.config/autostart/airdrop-linux.desktop"
  if [ "$purge" = 1 ]; then
    rm -rf "$home/.config/airdropd" "$home/.config/airdrop-linux"
  fi
fi

echo "airdropd uninstalled."
if [ "$purge" = 0 ]; then
  echo "Config preserved under /etc/airdropd (re-run with --purge to remove)."
fi
