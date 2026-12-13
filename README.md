# swipedial

Continuous touchpad swipe gestures for Linux, plus four and five-finger taps. Swipe four fingers up and the
volume follows your fingers, like on Windows or macOS, instead of jumping 5% per
swipe. Move back and it goes back down. Any command can be driven this way:
volume, brightness, zoom, whatever takes a `+N` / `-N`.

- Works with any touchpad libinput supports, under any Wayland compositor or X11
  (Hyprland, Sway, niri, GNOME, KDE…). It reads the touchpad itself, beside the
  compositor.
- Reads **touchpads only**, read-only. Other input devices are refused before
  they are opened. By default only the swipedial binary itself gets touchpad
  access: no `input` group, and no other program you run can read them.
- Tiny and idle when you're not swiping: a single Rust binary that sleeps on the
  libinput fd. Steps that arrive while a command is still running are merged
  into its next run, so slow commands never fall behind your fingers.

## Install

```sh
git clone https://github.com/jamers99/swipedial && cd swipedial
./install.sh            # builds with cargo, installs to /usr/local, enables the user service
```

Run it as your normal user; it uses `sudo` for the system files. Options:

- `--mode setgid` (default): only the swipedial binary can read touchpads. It
  is installed setgid to a `swipedial` group, and a udev rule gives that group
  read-only access to touchpads. Commands it runs drop the group again.
- `--mode uaccess`: every program in your login session can read touchpads,
  the same way your webcam and microphone already work. Simpler (no setgid
  binary), slightly broader.
- `--prefix DIR` (default `/usr/local`), `--no-build`, `--no-service`.

Remove with `./uninstall.sh` (same as `./install.sh --uninstall`; `--purge` also deletes your config).

### Packaging

Everything is a plain file, so packages need no install scripts:

| file | purpose |
| --- | --- |
| `/usr/bin/swipedial` | the daemon |
| `/usr/lib/sysusers.d/swipedial.conf` | creates the `swipedial` group (setgid mode) |
| `/usr/lib/tmpfiles.d/swipedial.conf` | makes the binary `root:swipedial 2755` (setgid mode) |
| `/usr/lib/udev/rules.d/70-swipedial.rules` | touchpad access (rule differs per mode) |
| `/usr/lib/systemd/user/swipedial.service` | user service, `WantedBy=graphical-session.target` |

`./install.sh --prefix /usr --destdir "$pkgdir" --no-build` stages them. An
Arch/Omarchy PKGBUILD is in `dist/arch/` (`cd dist/arch && makepkg -si`). After
installing a package, enable it per user:
`systemctl --user enable --now swipedial`.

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
distance = 25           # finger travel per step (~40 per mm); smaller = more sensitive
acceleration = 0.6      # faster swipes cover more; 0 = linear
command = "wpctl set-volume -l 1.0 @DEFAULT_AUDIO_SINK@ {abs}%{sign}"
```

Taps of four or five fingers can run a command too (libinput only does
one to three, as clicks):

```toml
[[tap]]
name = "play-pause"
fingers = 4
command = "playerctl play-pause"
```

A touch counts as a tap when every finger lifts within `max_ms` (default
300), without moving more than ~5 mm or turning into a swipe.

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
