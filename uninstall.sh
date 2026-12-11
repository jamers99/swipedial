#!/usr/bin/env bash
# Uninstall swipedial (either mode). Run as your normal user.
#
#   ./uninstall.sh                   remove from /usr/local
#   ./uninstall.sh --prefix /usr     if installed elsewhere
#   ./uninstall.sh --purge           also delete ~/.config/swipedial
set -euo pipefail

prefix=/usr/local purge=0
while (($#)); do
  case $1 in
    --prefix) prefix=${2:?}; shift ;;
    --purge) purge=1 ;;
    -h|--help) sed -n '2,7p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 1 ;;
  esac
  shift
done
((EUID != 0)) || { echo "run as your normal user (sudo is used where needed)" >&2; exit 1; }
libdir=$prefix/lib

systemctl --user disable --now swipedial 2>/dev/null || true

sudo rm -f "$prefix/bin/swipedial" \
  "$libdir/systemd/user/swipedial.service" \
  "$libdir/udev/rules.d/70-swipedial.rules" \
  "$libdir/sysusers.d/swipedial.conf" \
  "$libdir/tmpfiles.d/swipedial.conf"
sudo rm -rf "$prefix/share/doc/swipedial"
systemctl --user daemon-reload

# Take the setgid group's access back off touchpads, then drop the group.
if getent group swipedial >/dev/null; then
  for dev in /dev/input/event*; do
    udevadm info -q property "$dev" 2>/dev/null | grep -qx ID_INPUT_TOUCHPAD=1 &&
      sudo setfacl -x g:swipedial "$dev" 2>/dev/null || true
  done
  sudo groupdel swipedial
fi
sudo udevadm control --reload
sudo udevadm trigger --subsystem-match=input --property-match=ID_INPUT_TOUCHPAD=1 --action=change

if ((purge)); then
  rm -rf "${XDG_CONFIG_HOME:-$HOME/.config}/swipedial"
fi
echo "swipedial removed"
