#!/usr/bin/env bash
set -euo pipefail

project="$(cd "$(dirname "$0")/.." && pwd)"
binary="$project/target/release/airdropd-tray"
desktop="$project/data/airdropd.desktop"
icon="$project/data/airdropd.svg"
sym_active="$project/data/airdropd-active-symbolic.svg"
sym_off="$project/data/airdropd-off-symbolic.svg"
install_root="${XDG_DATA_HOME:-$HOME/.local/share}"

cargo build --manifest-path "$project/Cargo.toml" -p airdropd-tray --release
install -Dm755 "$binary" "$HOME/.local/bin/airdropd-tray"
install -Dm644 "$desktop" "$install_root/applications/airdropd.desktop"
install -Dm644 "$icon" "$install_root/icons/hicolor/scalable/apps/airdropd.svg"
install -Dm644 "$sym_active" "$install_root/icons/hicolor/scalable/status/airdropd-active-symbolic.svg"
install -Dm644 "$sym_off" "$install_root/icons/hicolor/scalable/status/airdropd-off-symbolic.svg"

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$install_root/applications" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -q -t -f "$install_root/icons/hicolor" >/dev/null 2>&1 || true
fi

printf 'installed=%s\n' "$HOME/.local/bin/airdropd-tray"
printf 'desktop=%s\n' "$install_root/applications/airdropd.desktop"
printf 'icon=%s\n' "$install_root/icons/hicolor/scalable/apps/airdropd.svg"
printf 'symbolic=%s\n' "$install_root/icons/hicolor/scalable/status/airdropd-active-symbolic.svg"
