#!/usr/bin/env bash
# Uninstall swipedial (either mode). Same as ./install.sh --uninstall.
#
#   ./uninstall.sh                   remove from /usr/local
#   ./uninstall.sh --prefix /usr     if installed elsewhere
#   ./uninstall.sh --purge           also delete ~/.config/swipedial
exec "$(dirname "$0")/install.sh" --uninstall "$@"
