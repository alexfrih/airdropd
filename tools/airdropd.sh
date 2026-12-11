#!/usr/bin/env bash
# AirDrop receiver on the Wi-Fi card, with the stock driver.
#
# The machine reaches the internet over the cable, so the Wi-Fi card leaves the
# access point and becomes an AWDL radio for as long as this runs:
#   - an ad-hoc cell joined to AWDL's BSSID holds the channel, gives the
#     firmware an address to ACK the phone's frames for, and a BSSID filter
#     that passes AWDL;
#   - filin injects and listens through a monitor interface beside it
#     (-F: never retunes) and exposes awdl0;
#   - luftlift receives on awdl0 as the desktop user.
# Stopping gives the Wi-Fi card back to NetworkManager.
#
# Runs as root (systemd, airdropd.service). Settings come from the
# environment, normally /etc/airdropd/airdropd.env.
set -uo pipefail

WIFI_IFACE=${WIFI_IFACE:-wlan0}
RECEIVER_USER=${RECEIVER_USER:-}
RECEIVER_NAME=${RECEIVER_NAME:-$(hostname 2>/dev/null || cat /etc/hostname 2>/dev/null || true)}
RECEIVER_NAME=${RECEIVER_NAME:-airdropd}
RECEIVER_MODEL=${RECEIVER_MODEL:-MacBookPro}
FLAGS=${FLAGS:-6}
OUTPUT_DIR=${OUTPUT_DIR:-}
CONFIRM_INCOMING=${CONFIRM_INCOMING:-0}
BIN_DIR=${BIN_DIR:-$(dirname "$(readlink -f "$0")")}
# 5 GHz first: an iPhone spends most of its AWDL slots on 5 GHz (ch 149 / 44)
# and only 1-2 slots in sixteen on 2.4 GHz ch 6. Prefer HT40+ on 5 GHz (iOS uses
# 40 MHz on 5 GHz, never on 2.4 GHz where HT40+ only widens our RX noise floor).
CELL_FREQS=${CELL_FREQS:-"5745 5220 2437"}
CELL_WIDTHS_5GHZ=${CELL_WIDTHS_5GHZ:-"HT40+ HT20"}
CELL_WIDTHS_2GHZ=${CELL_WIDTHS_2GHZ:-"HT20"}

MON=mon0
CELL_VIF=awdlibss0
HOST=awdl0
AWDL_BSSID=00:25:00:ff:94:73
RUN=/run/airdropd

filin_pid=""
luftlift_pid=""
cell=""
converted=0

log() { printf 'airdropd: %s\n' "$*" >&2; }
die() { log "$1"; exit "${2:-1}"; }

[ "$(id -u)" = 0 ] || die "must run as root" 2
[ -n "$RECEIVER_USER" ] || die "RECEIVER_USER is not set" 2
id "$RECEIVER_USER" >/dev/null 2>&1 || die "no such user: $RECEIVER_USER" 2
user_home=$(getent passwd "$RECEIVER_USER" | cut -d: -f6)
# Optional per-user overrides written by airdropd-tray Settings without sudo.
# Parsed strictly as data (never sourced/eval'd) and validated before use.
user_env="$user_home/.config/airdropd/airdropd.env"
if [ ! -f "$user_env" ] && [ -f "$user_home/.config/airdrop-linux/receiver.env" ]; then
  user_env="$user_home/.config/airdrop-linux/receiver.env"
fi
if [ -f "$user_env" ] && [ ! -L "$user_env" ]; then
  while IFS='=' read -r raw_k raw_v; do
    case "$raw_k" in
      ''|'#'*) continue ;;
    esac
    val=${raw_v%$'\r'}
    case "$raw_k" in
      RECEIVER_NAME)
        if [ -n "$val" ] && [ "${#val}" -le 64 ]; then
          RECEIVER_NAME=$val
        fi
        ;;
      RECEIVER_MODEL)
        case "$val" in
          MacBookPro|MacStudio|iMac|MacPro|Macmini|MacBookAir)
            RECEIVER_MODEL=$val
            ;;
        esac
        ;;
      OUTPUT_DIR)
        resolved=$(realpath -m -- "$val" 2>/dev/null || true)
        resolved_home=$(realpath -m -- "$user_home" 2>/dev/null || true)
        if [ -n "$resolved" ] && [ -n "$resolved_home" ] && \
           { [ "$resolved" = "$resolved_home" ] || [ "${resolved#"$resolved_home"/}" != "$resolved" ]; }; then
          OUTPUT_DIR=$resolved
        fi
        ;;
      CONFIRM_INCOMING)
        case "$val" in
          1|true|TRUE|yes|YES) CONFIRM_INCOMING=1 ;;
          0|false|FALSE|no|NO) CONFIRM_INCOMING=0 ;;
        esac
        ;;
    esac
  done < "$user_env"
fi
# luftlift runs as the user, so it writes only where the user may; the folder
# is created as the user too, never as root.
OUTPUT_DIR=${OUTPUT_DIR:-$user_home/Downloads}
# luftlift runs as the user, so it lives in the user's tree and is updated
# without root. filin runs as root and stays root-owned.
LUFTLIFT_BIN=${LUFTLIFT_BIN:-$user_home/.local/lib/airdropd/luftlift}
[ -x "$LUFTLIFT_BIN" ] || die "luftlift not found at $LUFTLIFT_BIN" 2
[ -e "/sys/class/net/$WIFI_IFACE/phy80211" ] || die "$WIFI_IFACE is not a Wi-Fi interface" 2

# Apple Silicon's Broadcom firmware can expose AWDL as a native awdl0 netdev
# through the Aurora brcmfmac driver. That path does not provide a monitor
# interface for filin, so let the native AWDL helpers own the radio and run the
# same luftlift receiver directly on awdl0. Other adapters (or brcmfmac with
# awdl=0) keep using the userspace AWDL implementation below.
wifi_driver=$(basename "$(readlink -f "/sys/class/net/$WIFI_IFACE/device/driver" 2>/dev/null)" 2>/dev/null || true)
awdl_param=$(cat /sys/module/brcmfmac/parameters/awdl 2>/dev/null || true)
case "$wifi_driver:$awdl_param" in
  brcmfmac*:""|brcmfmac*:0|brcmfmac*:N|brcmfmac*:n) ;;
  brcmfmac*:*)
    NATIVE_AWDL_DIR=${NATIVE_AWDL_DIR:-/usr/lib/omdrop}
    NATIVE_AWDL="$NATIVE_AWDL_DIR/omdrop-discoverable"
    NATIVE_AWDL_UP="$NATIVE_AWDL_DIR/awdl-up"
    [ -x "$NATIVE_AWDL" ] && [ -x "$NATIVE_AWDL_UP" ] || die "native Broadcom AWDL is available in this kernel; install brcmfmac-awdl-dkms for its radio helpers" 2
    log "using firmware-native AWDL on $WIFI_IFACE"
    "$NATIVE_AWDL_UP" || die "could not prepare firmware-native AWDL; check the Wi-Fi channel and radio logs"
    "$NATIVE_AWDL" start 0 || die "could not start firmware-native AWDL"
    native_awdl_started=1
    native_cleanup() {
      set +e
      if [ -n "$luftlift_pid" ]; then
        kill "$luftlift_pid" 2>/dev/null
        wait "$luftlift_pid" 2>/dev/null
      fi
      if [ "$native_awdl_started" = 1 ]; then
        "$NATIVE_AWDL" stop >/dev/null 2>&1
      fi
    }
    trap native_cleanup EXIT
    trap 'exit 0' INT TERM

    runuser -u "$RECEIVER_USER" -- mkdir -p -- "$OUTPUT_DIR" || die "cannot create $OUTPUT_DIR"
    uid=$(id -u "$RECEIVER_USER")
    user_lang=${LANG:-}
    if [ -z "$user_lang" ] && [ -f "$user_home/.config/locale.conf" ]; then
      user_lang=$(awk -F= '$1=="LANG"{gsub(/["\r]/,"",$2); print $2; exit}' "$user_home/.config/locale.conf" 2>/dev/null || true)
    fi
    if [ -z "$user_lang" ] && [ -f /etc/locale.conf ]; then
      user_lang=$(awk -F= '$1=="LANG"{gsub(/["\r]/,"",$2); print $2; exit}' /etc/locale.conf 2>/dev/null || true)
    fi
    luftlift_args=(-i awdl0 receive -o "$OUTPUT_DIR" -n "$RECEIVER_NAME" -m "$RECEIVER_MODEL" -F "$FLAGS")
    if [ "$CONFIRM_INCOMING" = 1 ]; then
      luftlift_args+=(--confirm)
    fi
    runuser -u "$RECEIVER_USER" -- env \
      HOME="$user_home" \
      LANG="${user_lang:-C.UTF-8}" \
      RUST_LOG="${LUFTLIFT_LOG:-luftlift_rs=info}" \
      DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$uid/bus" \
      XDG_RUNTIME_DIR="/run/user/$uid" \
      "$LUFTLIFT_BIN" "${luftlift_args[@]}" &
    luftlift_pid=$!
    log "receiving as \"$RECEIVER_NAME\" ($RECEIVER_MODEL) into $OUTPUT_DIR on awdl0"
    wait "$luftlift_pid" || die "luftlift exited"
    exit 0
    ;;
esac

[ -x "$BIN_DIR/filin" ] || die "filin not found in $BIN_DIR" 2

phy=$(basename "$(readlink -f "/sys/class/net/$WIFI_IFACE/phy80211")")
sta_mac=$(cat "/sys/class/net/$WIFI_IFACE/address")
mkdir -p "$RUN"

restore() {
  set +e
  [ -n "$luftlift_pid" ] && kill "$luftlift_pid" 2>/dev/null
  [ -n "$filin_pid" ] && kill "$filin_pid" 2>/dev/null
  [ -n "$luftlift_pid" ] && wait "$luftlift_pid" 2>/dev/null
  [ -n "$filin_pid" ] && wait "$filin_pid" 2>/dev/null
  ip link delete "$HOST" 2>/dev/null
  iw dev "$MON" del 2>/dev/null
  if [ -n "$cell" ]; then
    iw dev "$cell" ibss leave 2>/dev/null
    ip link set "$cell" down 2>/dev/null
  fi
  if [ "$converted" = 1 ]; then
    iw dev "$WIFI_IFACE" set type managed
    sysctl -qw "net.ipv6.conf.$WIFI_IFACE.disable_ipv6=$(cat "$RUN/ipv6" 2>/dev/null || echo 0)"
  else
    iw dev "$CELL_VIF" del 2>/dev/null
  fi
  ip link set "$WIFI_IFACE" up 2>/dev/null
  nmcli device set "$WIFI_IFACE" managed yes >/dev/null 2>&1
  log "stopped; $WIFI_IFACE is back with NetworkManager"
}
trap restore EXIT
trap 'exit 0' INT TERM

# Leftovers from a run that was killed before it could clean up.
iw dev "$MON" del 2>/dev/null
ip link delete "$HOST" 2>/dev/null
iw dev "$CELL_VIF" del 2>/dev/null

nmcli device set "$WIFI_IFACE" managed no >/dev/null 2>&1
# Intel iwlwifi uses LAR (Location-Aware Regulatory): at boot before any scan,
# the card sits in country 00 with every 5 GHz channel marked "no IR", forcing a
# fallback to slow 2.4 GHz channel 6. An active scan probes nearby APs for
# 802.11d Country IEs so LAR switches phy0 to the local country (e.g. FR).
# Crucially, we bring $MON UP *before* taking $WIFI_IFACE down: if open_count
# on the phy ever hits 0, mac80211 stops the device, rebooting the Intel
# firmware and resetting phy0 back to country 00.
if iw phy "$phy" info 2>/dev/null | grep -Eq '5745(\.0)? MHz.*no IR' \
   && iw phy "$phy" info 2>/dev/null | grep -Eq '5220(\.0)? MHz.*no IR'; then
  log "5 GHz channels are no-IR on $phy; running active scan for regulatory domain"
  for _ in $(seq 12); do ip link set "$WIFI_IFACE" up 2>/dev/null && break; sleep 0.25; done
  # Right after NetworkManager releases $WIFI_IFACE, wpa_supplicant may still
  # hold a scan in progress (EBUSY). Retry until our scan actually runs.
  for _ in $(seq 10); do
    iw dev "$WIFI_IFACE" scan >/dev/null 2>&1 && break
    sleep 0.5
  done
  for _ in $(seq 8); do
    iw phy "$phy" info 2>/dev/null | grep -Eq '5745(\.0)? MHz.*no IR' || break
    sleep 0.25
  done
  reg_country=$(iw reg get 2>/dev/null | awk -v p="$phy" '$0 ~ "^phy#" substr(p, 4) " " {f=1; next} f && /^country / {print $2; exit}')
  ch5_status=$(iw phy "$phy" info 2>/dev/null | grep -E '5220(\.0)? MHz|5745(\.0)? MHz' | tr '\n' ';' | sed 's/[[:space:]]\+/ /g')
  log "$phy regulatory country after scan: ${reg_country:-unknown} ($ch5_status)"
fi

# Hold the phy open via $MON before taking $WIFI_IFACE down so the firmware
# never restarts and keeps the LAR regulatory country learned above.
mon_up=0
if iw phy "$phy" interface add "$MON" type monitor 2>/dev/null; then
  ip link set "$MON" address "$sta_mac"
  if ip link set "$MON" up 2>/dev/null; then
    mon_up=1
    nmcli device set "$MON" managed no >/dev/null 2>&1
  fi
fi

ip link set "$WIFI_IFACE" down

# The ad-hoc cell. Some Intel cards refuse an ad-hoc interface beside the
# station, even down; there the station itself becomes the cell.
if iw phy "$phy" interface add "$CELL_VIF" type ibss 2>/dev/null; then
  cell=$CELL_VIF
  ip link set "$cell" address "$sta_mac"
else
  sysctl -n "net.ipv6.conf.$WIFI_IFACE.disable_ipv6" > "$RUN/ipv6" 2>/dev/null
  iw dev "$WIFI_IFACE" set type ibss || die "could not create an ad-hoc interface on $phy"
  cell=$WIFI_IFACE
  converted=1
fi
# IP runs on awdl0. Left alone, the kernel and avahi would take the cell for a
# network too and send plain IPv6 on AWDL's BSSID.
sysctl -qw "net.ipv6.conf.$cell.disable_ipv6=1"
# Right after NetworkManager lets go of the card the driver may still answer
# "busy" for a moment.
for _ in $(seq 20); do ip link set "$cell" up 2>/dev/null && break; sleep 0.25; done
ip link set "$cell" up || die "could not bring $cell up"

reg_country_handoff=$(iw reg get 2>/dev/null | awk -v p="$phy" '$0 ~ "^phy#" substr(p, 4) " " {f=1; next} f && /^country / {print $2; exit}')
log "$phy regulatory country before ibss join: ${reg_country_handoff:-unknown}"

# HT40+/HT20: an iPhone sends unicast at HT rates, which a non-HT cell neither
# receives nor ACKs. Prefer 40 MHz on 5 GHz and HT20 on 2.4 GHz. The cell
# beacons as rarely as it may (10000 TU): its beacons carry AWDL's BSSID, which
# no AWDL device beacons with.
freq=""
width=""
for f in $CELL_FREQS; do
  if [ "$f" -ge 5000 ]; then
    widths=$CELL_WIDTHS_5GHZ
  else
    widths=$CELL_WIDTHS_2GHZ
  fi
  for w in $widths; do
    iw dev "$cell" ibss join airdrop "$f" "$w" fixed-freq "$AWDL_BSSID" beacon-interval 10000 2>/dev/null || continue
    for _ in $(seq 40); do
      iw dev "$cell" link 2>/dev/null | grep -q '^Joined IBSS' && { freq=$f; width=$w; break; }
      sleep 0.05
    done
    [ -n "$freq" ] && break
    iw dev "$cell" ibss leave 2>/dev/null
  done
  [ -n "$freq" ] && break
done
case "$freq" in
  2437) channel=6 ;;
  5220) channel=44 ;;
  5745) channel=149 ;;
  *) die "the ad-hoc cell started on none of: $CELL_FREQS" ;;
esac
log "ad-hoc cell $cell on channel $channel ($freq MHz, $width)"

if [ "$mon_up" = 0 ]; then
  iw phy "$phy" interface add "$MON" type monitor || die "could not create $MON"
  ip link set "$MON" address "$sta_mac"
  ip link set "$MON" up || die "could not bring $MON up"
  nmcli device set "$MON" managed no >/dev/null 2>&1
fi
nmcli device set "$cell" managed no >/dev/null 2>&1

RUST_LOG=${FILIN_LOG:-filin_rs=info} "$BIN_DIR/filin" -i "$MON" -c "$channel" -h "$HOST" -N -F -f &
filin_pid=$!

for _ in $(seq 200); do ip link show "$HOST" >/dev/null 2>&1 && break; sleep 0.05; done
ip link show "$HOST" >/dev/null 2>&1 || die "filin did not create $HOST"
nmcli device set "$HOST" managed no >/dev/null 2>&1
# No duplicate address detection on awdl0: its link-local comes from our own
# MAC on a link only we create, and DAD holds it "tentative" for a second.
sysctl -qw "net.ipv6.conf.$HOST.accept_dad=0"
ll=""
for _ in $(seq 40); do
  ll=$(ip -6 addr show dev "$HOST" scope link 2>/dev/null | awk '/inet6/ {print $2; exit}')
  [ -n "$ll" ] && break
  sleep 0.05
done
if [ -n "$ll" ] && ip -6 addr show dev "$HOST" scope link | grep -q tentative; then
  ip -6 addr del "$ll" dev "$HOST"
  ip -6 addr add "$ll" dev "$HOST" scope link nodad
fi

runuser -u "$RECEIVER_USER" -- mkdir -p -- "$OUTPUT_DIR" || die "cannot create $OUTPUT_DIR"
uid=$(id -u "$RECEIVER_USER")
# Forward system/user locale so desktop notifications match the user's language.
user_lang=${LANG:-}
if [ -z "$user_lang" ] && [ -f "$user_home/.config/locale.conf" ]; then
  user_lang=$(awk -F= '$1=="LANG"{gsub(/["\r]/,"",$2); print $2; exit}' "$user_home/.config/locale.conf" 2>/dev/null || true)
fi
if [ -z "$user_lang" ] && [ -f /etc/locale.conf ]; then
  user_lang=$(awk -F= '$1=="LANG"{gsub(/["\r]/,"",$2); print $2; exit}' /etc/locale.conf 2>/dev/null || true)
fi
luftlift_args=(-i "$HOST" receive -o "$OUTPUT_DIR" -n "$RECEIVER_NAME" -m "$RECEIVER_MODEL" -F "$FLAGS")
if [ "$CONFIRM_INCOMING" = 1 ]; then
  luftlift_args+=(--confirm)
fi
runuser -u "$RECEIVER_USER" -- env \
  HOME="$user_home" \
  LANG="${user_lang:-C.UTF-8}" \
  RUST_LOG="${LUFTLIFT_LOG:-luftlift_rs=info}" \
  DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$uid/bus" \
  XDG_RUNTIME_DIR="/run/user/$uid" \
  "$LUFTLIFT_BIN" "${luftlift_args[@]}" &
luftlift_pid=$!
log "receiving as \"$RECEIVER_NAME\" ($RECEIVER_MODEL) into $OUTPUT_DIR (channel $channel, confirm=$CONFIRM_INCOMING)"

# A driver that reloads after a firmware crash takes the monitor interface
# with it while filin keeps running: leave, and systemd starts us again.
while kill -0 "$filin_pid" 2>/dev/null && kill -0 "$luftlift_pid" 2>/dev/null; do
  ip link show "$MON" >/dev/null 2>&1 || die "$MON is gone; the driver may have reloaded"
  sleep 2
done
die "a receiver process exited"
