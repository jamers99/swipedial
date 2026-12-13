# swipedial

Touchpad volume that follows your fingers, like on Windows: swipe four fingers
up or down and the volume tracks the swipe, faster swipes go further. Also
four-finger tap for play/pause. Works on any Linux desktop and any touchpad
libinput supports, and can drive any command (brightness, zoom, …).

## Install

```sh
git clone https://github.com/jamers99/swipedial && cd swipedial
./install.sh
```

This builds it, installs it, and starts it at login. Only swipedial itself can
read the touchpad, and nothing else. Remove it with `./uninstall.sh`.
`./install.sh --help` lists the options. Arch users can use `dist/arch/PKGBUILD`.

## Configure

```sh
mkdir -p ~/.config/swipedial
swipedial --print-config > ~/.config/swipedial/config.toml
systemctl --user restart swipedial   # after each edit
```

```toml
[[dial]]
fingers = 4
axis = "vertical"
command = "wpctl set-volume -l 1.0 @DEFAULT_AUDIO_SINK@ {abs}%{sign}"

[[tap]]
fingers = 4
command = "playerctl play-pause"
```

The example config explains sensitivity and the other settings.

Turn off your desktop's own gesture for the same swipe, so they don't both
react.

## License

MIT
