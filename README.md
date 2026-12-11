# swipedial

Continuous touchpad swipe gestures for Linux. Swipe four fingers up and the
volume follows your fingers, like on Windows or macOS, instead of jumping 5% per
swipe. Move back and it goes back down. Any command can be driven this way:
volume, brightness, zoom, whatever takes a `+N` / `-N`.

- Works with any touchpad libinput supports, under any Wayland compositor or X11
  (Hyprland, Sway, niri, GNOME, KDE…). It reads the touchpad itself, beside the
  compositor.
- Reads **touchpads only**. Other input devices are refused before they are
  opened, and the udev rule below grants access to touchpads only, so you don't
  need to join the `input` group (which would expose your keyboard).
- Tiny and idle when you're not swiping: a single Rust binary that sleeps on the
  libinput fd. Steps that arrive while a command is still running are merged
  into its next run, so slow commands never fall behind your fingers.

## Install

```sh
cargo install --git https://github.com/jamers99/swipedial   # or: cargo build --release
install -Dm755 ~/.cargo/bin/swipedial ~/.local/bin/swipedial
```

Let your login session read touchpads (one-time, needs root):

```sh
sudo install -Dm644 dist/70-swipedial-touchpad.rules /etc/udev/rules.d/70-swipedial-touchpad.rules
sudo udevadm control --reload && sudo udevadm trigger --subsystem-match=input --action=change
```

Run it at login with the systemd user service:

```sh
install -Dm644 dist/swipedial.service ~/.config/systemd/user/swipedial.service
systemctl --user enable --now swipedial
journalctl --user -u swipedial -f      # should list your touchpad
```

(Or start `swipedial` from your compositor's autostart, e.g. Hyprland `exec-once`.)

## Configure

Without a config file you get four-finger vertical swipes controlling PipeWire
volume. To change that:

```sh
mkdir -p ~/.config/swipedial
swipedial --print-config > ~/.config/swipedial/config.toml
```

```toml
[[dial]]
name = "volume"
fingers = 4             # 3, 4 or 5
axis = "vertical"       # or "horizontal"; up/right is positive
distance = 40           # finger travel per step (~40 per mm); smaller = more sensitive
command = "wpctl set-volume -l 1.0 @DEFAULT_AUDIO_SINK@ {abs}%{sign}"
```

`{delta}` (signed, e.g. `-2`), `{abs}` (`2`) and `{sign}` (`-`) are replaced
with the step count. The example config has PulseAudio, Omarchy and
brightnessctl variants. Restart the service after editing:
`systemctl --user restart swipedial`. Use `swipedial -v` to see swipes and
commands as they happen.

### Free the swipe in your desktop

swipedial doesn't stop your compositor from also seeing the swipe. Unbind the
same finger count and direction there, or both will react. For example in
Hyprland, remove any `gesture = 4, up/down/vertical, …` lines
(`hl.gesture({ fingers = 4, direction = "up", … })` in Lua configs). GNOME uses
3 and 4-finger swipes for workspaces, so pick a finger count it doesn't use, or
turn its gestures off.

## How it works

swipedial opens its own libinput context on your seat and keeps only devices
udev marks `ID_INPUT_TOUCHPAD=1`. libinput recognises the swipe exactly as your
compositor does. The first ~25 units of travel pick vertical or horizontal,
then the travel along that axis (unaccelerated, so it tracks your fingers
linearly) is turned into whole steps for the matching dial.

## License

MIT
