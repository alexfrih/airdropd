#!/usr/bin/env bash
# Install airdropd as a system service that starts at boot.
#
#   sudo tools/install.sh [USER]
#
# Copies filin (from target/release) and the daemon launcher into
# /usr/local/libexec/airdropd and luftlift into USER's ~/.local/lib/airdropd,
# writes /etc/airdropd/airdropd.env once, keeps NetworkManager off the AWDL
# interfaces, opens AirDrop's ports on awdl0 only, lets USER start/stop/restart
# airdropd.service without a password, then enables and (re)starts it.
set -euo pipefail

[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 2; }
project=$(cd "$(dirname "$0")/.." && pwd)
user=${1:-${SUDO_USER:-}}
[ -n "$user" ] && id "$user" >/dev/null 2>&1 || { echo "usage: sudo $0 USER" >&2; exit 2; }
bin=${BIN_SRC:-$project/target/release}
dest=/usr/local/libexec/airdropd

for f in filin luftlift; do
  [ -x "$bin/$f" ] || { echo "missing $bin/$f: build with cargo build --release first" >&2; exit 2; }
done
home=$(getent passwd "$user" | cut -d: -f6)

# Seamlessly migrate from legacy airdrop-receiver.service if present.
if [ -f /etc/systemd/system/airdrop-receiver.service ]; then
  systemctl disable --now airdrop-receiver.service >/dev/null 2>&1 || true
  rm -f /etc/systemd/system/airdrop-receiver.service
  rm -f /etc/polkit-1/rules.d/50-airdrop-receiver.rules
  rm -f /etc/NetworkManager/conf.d/99-airdrop-unmanaged.conf
  rm -rf /usr/local/libexec/airdrop-linux
fi

install -d -m 0755 "$dest"
install -m 0755 "$bin/filin" "$dest/"
install -m 0755 "$project/tools/airdropd.sh" "$dest/airdropd"
# luftlift runs as $user: it goes in their tree, so updating it needs no root.
rm -f "$dest/luftlift"
runuser -u "$user" -- install -D -m 0755 "$bin/luftlift" "$home/.local/lib/airdropd/luftlift"

install -d -m 0755 /etc/airdropd
if [ ! -e /etc/airdropd/airdropd.env ]; then
  if [ -f /etc/airdrop-linux/receiver.env ]; then
    cp /etc/airdrop-linux/receiver.env /etc/airdropd/airdropd.env
  else
    cat > /etc/airdropd/airdropd.env <<EOF
# airdropd.service settings. Run "sudo systemctl restart airdropd" after a change.
RECEIVER_USER=$user
RECEIVER_NAME=$(hostname 2>/dev/null || cat /etc/hostname 2>/dev/null || echo airdropd)
WIFI_IFACE=$(for d in /sys/class/net/*/phy80211; do basename "$(dirname "$d")"; break; done)
OUTPUT_DIR=$home/Downloads
FLAGS=6
# Set to 1 to prompt via desktop notification (Accept / Decline) before each transfer.
CONFIRM_INCOMING=0
EOF
  fi
fi

cat > /etc/NetworkManager/conf.d/99-airdropd-unmanaged.conf <<'EOF'
[keyfile]
unmanaged-devices=interface-name:awdl0;interface-name:mon0;interface-name:awdlibss0
EOF
nmcli general reload conf >/dev/null 2>&1 || true

if command -v ufw >/dev/null 2>&1; then
  ufw allow in on awdl0 to any port 8771 proto tcp comment 'airdropd receiver' >/dev/null
  ufw allow in on awdl0 to any port 5353 proto udp comment 'airdropd discovery' >/dev/null
elif command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
  firewall-cmd --permanent --get-zones | grep -qw airdropd \
    || firewall-cmd --permanent --new-zone=airdropd >/dev/null
  firewall-cmd --permanent --zone=airdropd --add-interface=awdl0 >/dev/null 2>&1 || true
  firewall-cmd --permanent --zone=airdropd --add-port=8771/tcp >/dev/null 2>&1 || true
  firewall-cmd --permanent --zone=airdropd --add-port=5353/udp >/dev/null 2>&1 || true
  firewall-cmd --reload >/dev/null
fi

cat > /etc/polkit-1/rules.d/50-airdropd.rules <<EOF
// $user may start, stop and restart airdropd without a password.
polkit.addRule(function(action, subject) {
  if (action.id == "org.freedesktop.systemd1.manage-units" &&
      action.lookup("unit") == "airdropd.service" &&
      subject.user == "$user") {
    var verb = action.lookup("verb");
    if (verb == "start" || verb == "stop" || verb == "restart") {
      return polkit.Result.YES;
    }
  }
});
EOF

cat > /etc/systemd/system/airdropd.service <<EOF
[Unit]
Description=airdropd — native AirDrop receiver daemon on the Wi-Fi card
After=NetworkManager.service
Wants=NetworkManager.service
StartLimitIntervalSec=300
StartLimitBurst=10

[Service]
EnvironmentFile=/etc/airdropd/airdropd.env
Environment=BIN_DIR=$dest
ExecStart=$dest/airdropd
KillMode=mixed
TimeoutStopSec=20
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF
systemctl daemon-reload
systemctl enable airdropd.service >/dev/null 2>&1
systemctl restart airdropd.service
sleep 3
systemctl --no-pager --lines=8 status airdropd.service || true
