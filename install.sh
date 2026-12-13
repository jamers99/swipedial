#!/usr/bin/env bash
# Install or uninstall swipedial. Run as your normal user; sudo is used for
# system files.
#
#   ./install.sh                     build, install to /usr/local, setgid mode, enable service
#   ./install.sh --mode uaccess      let your whole login session read touchpads instead
#   ./install.sh --prefix /usr --destdir "$pkgdir" --no-build   stage files for a package
#   ./install.sh --uninstall [--purge]   remove (--purge also deletes your config)
#
# Modes:
#   setgid   (default) only the swipedial binary can read touchpads. It runs
#            setgid to a "swipedial" group that udev gives read-only access.
#   uaccess  every program in your login session can read touchpads (the same
#            way your webcam and microphone work). Simpler, no setgid binary.
set -euo pipefail
cd "$(dirname "$0")"

prefix=/usr/local destdir= mode=setgid build=1 service=1 uninstall=0 purge=0
usage() { sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'; exit "${1:-0}"; }
while (($#)); do
  case $1 in
    --prefix) prefix=${2:?}; shift ;;
    --destdir) destdir=${2:?}; shift ;;
    --mode) mode=${2:?}; shift ;;
    --no-build) build=0 ;;
    --no-service) service=0 ;;
    --uninstall) uninstall=1 ;;
    --purge) purge=1 ;;
    -h|--help) usage ;;
    *) echo "unknown option: $1" >&2; usage 1 ;;
  esac
  shift
done
[[ $mode == setgid || $mode == uaccess ]] || { echo "--mode must be setgid or uaccess" >&2; exit 1; }

# Everything swipedial installs. udev and systemd search .../lib, not
# /usr/local/share.
bindir=$prefix/bin libdir=$prefix/lib
D=$destdir
bin_path=$D$bindir/swipedial
unit_path=$D$libdir/systemd/user/swipedial.service
rules_path=$D$libdir/udev/rules.d/70-swipedial.rules
sysusers_path=$D$libdir/sysusers.d/swipedial.conf
tmpfiles_path=$D$libdir/tmpfiles.d/swipedial.conf
doc_dir=$D$prefix/share/doc/swipedial

# Staging into a package: just lay files out, activate nothing.
if [[ -n $destdir ]]; then
  sudo() { "$@"; }
  service=0
elif ((EUID == 0)); then
  echo "run as your normal user (sudo is used where needed)" >&2; exit 1
fi

# Device ACLs outlive the udev rule that set them, so before re-applying
# rules take every swipedial grant (either mode's) off present touchpads;
# the trigger then re-adds whatever the installed rule says.
reapply_touchpad_access() {
  local syspath dev
  for syspath in $(udevadm trigger --dry-run --verbose --subsystem-match=input \
      --sysname-match='event*' --property-match=ID_INPUT_TOUCHPAD=1); do
    dev=/dev/input/${syspath##*/}
    sudo setfacl -x g:swipedial "$dev" 2>/dev/null || true
    sudo setfacl -x "u:$(id -un)" "$dev" 2>/dev/null || true
  done
  sudo udevadm control --reload
  sudo udevadm trigger --subsystem-match=input --property-match=ID_INPUT_TOUCHPAD=1 --action=change
  sudo udevadm settle
}

drop_group() {
  if getent group swipedial >/dev/null; then sudo groupdel swipedial; fi
}

if ((uninstall)); then
  if [[ -z $destdir ]]; then systemctl --user disable --now swipedial 2>/dev/null || true; fi
  sudo rm -f "$bin_path" "$unit_path" "$rules_path" "$sysusers_path" "$tmpfiles_path"
  sudo rm -rf "$doc_dir"
  [[ -n $destdir ]] && exit 0
  systemctl --user daemon-reload
  reapply_touchpad_access
  drop_group
  ((purge)) && rm -rf "${XDG_CONFIG_HOME:-$HOME/.config}/swipedial"
  echo "swipedial removed"
  exit 0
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
for f in swipedial.service tmpfiles.conf; do
  sed "s|@BINDIR@|$bindir|g" "dist/$f.in" > "$tmp/$f"
done

echo "installing ($mode mode) to ${D}${prefix}"
sudo install -Dm755 "$bin" "$bin_path"
sudo install -Dm644 "$tmp/swipedial.service" "$unit_path"
sudo install -Dm644 "dist/70-swipedial-$mode.rules" "$rules_path"
sudo install -Dm644 config.example.toml "$doc_dir/config.example.toml"
if [[ $mode == setgid ]]; then
  sudo install -Dm644 dist/sysusers.conf "$sysusers_path"
  sudo install -Dm644 "$tmp/tmpfiles.conf" "$tmpfiles_path"
else
  sudo rm -f "$sysusers_path" "$tmpfiles_path"
fi
[[ -n $destdir ]] && { echo "staged in $destdir"; exit 0; }

# Activate: create the group and set the setgid bit (what a package manager's
# sysusers/tmpfiles hooks do), then re-apply touchpad access.
if [[ $mode == setgid ]]; then
  sudo systemd-sysusers "$sysusers_path"
  sudo systemd-tmpfiles --create "$tmpfiles_path"
fi
reapply_touchpad_access
[[ $mode == uaccess ]] && drop_group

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
