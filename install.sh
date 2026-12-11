#!/usr/bin/env bash
# Install swipedial. Run as your normal user; sudo is used for system files.
#
#   ./install.sh                     build, install to /usr/local, setgid mode, enable service
#   ./install.sh --mode uaccess      let your whole login session read touchpads instead
#   ./install.sh --prefix /usr --destdir "$pkgdir" --no-build   stage files for a package
#
# Modes:
#   setgid   (default) only the swipedial binary can read touchpads. It runs
#            setgid to a "swipedial" group that udev gives read-only access.
#   uaccess  every program in your login session can read touchpads (the same
#            way your webcam and microphone work). Simpler, no setgid binary.
set -euo pipefail
cd "$(dirname "$0")"

prefix=/usr/local destdir= mode=setgid build=1 service=1
usage() { sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit "${1:-0}"; }
while (($#)); do
  case $1 in
    --prefix) prefix=${2:?}; shift ;;
    --destdir) destdir=${2:?}; shift ;;
    --mode) mode=${2:?}; shift ;;
    --no-build) build=0 ;;
    --no-service) service=0 ;;
    -h|--help) usage ;;
    *) echo "unknown option: $1" >&2; usage 1 ;;
  esac
  shift
done
[[ $mode == setgid || $mode == uaccess ]] || { echo "--mode must be setgid or uaccess" >&2; exit 1; }

bindir=$prefix/bin libdir=$prefix/lib
# udev and systemd do not search /usr/local/share, only .../lib.
rulesdir=$libdir/udev/rules.d

# Staging into a package: just lay files out, activate nothing.
if [[ -n $destdir ]]; then
  sudo() { "$@"; }
  service=0
elif ((EUID == 0)); then
  echo "run as your normal user (sudo is used where needed)" >&2; exit 1
fi

if ((build)); then
  ${CARGO:-cargo} build --release --locked
fi
bin=target/release/swipedial
[[ -x $bin ]] || { echo "$bin not found; build first or drop --no-build" >&2; exit 1; }
if [[ $mode == setgid && -z $destdir ]] && ! command -v setfacl >/dev/null; then
  echo "setgid mode needs setfacl (package: acl)" >&2; exit 1
fi

tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
sed "s|@BINDIR@|$bindir|g" dist/swipedial.service.in > "$tmp/swipedial.service"
sed "s|@BINDIR@|$bindir|g" dist/tmpfiles.conf.in > "$tmp/tmpfiles.conf"

D=$destdir
echo "installing ($mode mode) to ${D}${prefix}"
sudo install -Dm755 "$bin" "$D$bindir/swipedial"
sudo install -Dm644 "$tmp/swipedial.service" "$D$libdir/systemd/user/swipedial.service"
sudo install -Dm644 "dist/70-swipedial-$mode.rules" "$D$rulesdir/70-swipedial.rules"
sudo install -Dm644 config.example.toml "$D$prefix/share/doc/swipedial/config.example.toml"
if [[ $mode == setgid ]]; then
  sudo install -Dm644 dist/sysusers.conf "$D$libdir/sysusers.d/swipedial.conf"
  sudo install -Dm644 "$tmp/tmpfiles.conf" "$D$libdir/tmpfiles.d/swipedial.conf"
else
  sudo rm -f "$D$libdir/sysusers.d/swipedial.conf" "$D$libdir/tmpfiles.d/swipedial.conf"
fi
[[ -n $destdir ]] && { echo "staged in $destdir"; exit 0; }

# Activate: create the group and set the setgid bit (what a package manager's
# sysusers/tmpfiles hooks do), then re-apply udev rules to present touchpads.
if [[ $mode == setgid ]]; then
  sudo systemd-sysusers "$libdir/sysusers.d/swipedial.conf"
  sudo systemd-tmpfiles --create "$libdir/tmpfiles.d/swipedial.conf"
  # Coming from uaccess mode: take your user's access back off touchpads.
  for dev in /dev/input/event*; do
    udevadm info -q property "$dev" 2>/dev/null | grep -qx ID_INPUT_TOUCHPAD=1 &&
      sudo setfacl -x "u:$(id -un)" "$dev" 2>/dev/null || true
  done
else
  # Coming from setgid mode: take the group's access back off touchpads.
  getent group swipedial >/dev/null && for dev in /dev/input/event*; do
    udevadm info -q property "$dev" 2>/dev/null | grep -qx ID_INPUT_TOUCHPAD=1 &&
      sudo setfacl -x g:swipedial "$dev" 2>/dev/null || true
  done
  getent group swipedial >/dev/null && sudo groupdel swipedial || true
fi
sudo udevadm control --reload
sudo udevadm trigger --subsystem-match=input --property-match=ID_INPUT_TOUCHPAD=1 --action=change
sudo udevadm settle

if ((service)); then
  systemctl --user daemon-reload
  systemctl --user enable swipedial
  # libinput only notices access on device add, so start fresh.
  systemctl --user restart swipedial
  echo "service running: journalctl --user -u swipedial -f"
fi
[[ -e ${XDG_CONFIG_HOME:-$HOME/.config}/swipedial/config.toml ]] ||
  echo "config: swipedial --print-config > ~/.config/swipedial/config.toml"
echo "done. Unbind the same swipe in your compositor so both don't react."
