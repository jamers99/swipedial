//! swipedial — continuous touchpad swipe gestures for Linux.
//!
//! Opens touchpads (and only touchpads) through libinput, follows multi-finger
//! swipes as they move, and turns finger travel into steps for a command such
//! as a volume change.

mod config;

use config::{Axis, Config, Dial};
use input::event::gesture::{GestureEventCoordinates, GestureEventTrait, GestureSwipeEvent};
use input::event::{DeviceEvent, Event, EventTrait, GestureEvent};
use input::{Libinput, LibinputInterface};
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

const USAGE: &str = "\
usage: swipedial [options]

Continuous touchpad swipe gestures via libinput.

options:
  -c, --config <path>   config file (default: ~/.config/swipedial/config.toml)
  -v, --verbose         log swipes and commands
      --print-config    print the example config and exit
  -h, --help            show this help
  -V, --version         show version";

macro_rules! log {
    ($($arg:tt)*) => { eprintln!("swipedial: {}", format!($($arg)*)) };
}

/// Opens touchpads only; every other input device is refused before it is
/// touched, so swipedial never reads keyboards even when it could.
struct TouchpadsOnly {
    denied: bool,
}

fn is_touchpad(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false };
    let Ok(dev) = udev::Device::from_devnum(udev::DeviceType::Character, meta.rdev()) else {
        return false;
    };
    dev.property_value("ID_INPUT_TOUCHPAD").is_some_and(|v| v == "1")
}

impl LibinputInterface for TouchpadsOnly {
    fn open_restricted(&mut self, path: &Path, flags: i32) -> Result<OwnedFd, i32> {
        if !is_touchpad(path) {
            return Err(libc::ENODEV);
        }
        // Read-only, whatever libinput asks for: following swipes never needs
        // to write to a touchpad, and the setgid install grants read only.
        OpenOptions::new()
            .custom_flags(flags & !libc::O_ACCMODE)
            .read(true)
            .open(path)
            .map(OwnedFd::from)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::PermissionDenied && !self.denied {
                    self.denied = true;
                    log!(
                        "permission denied opening {} — run install.sh (see README)",
                        path.display()
                    );
                }
                e.raw_os_error().unwrap_or(libc::EIO)
            })
    }

    fn close_restricted(&mut self, fd: OwnedFd) {
        drop(File::from(fd));
    }
}

/// Runs a dial's command, merging steps that arrive while the previous run is
/// still going so a slow command never lags behind the fingers.
struct Runner {
    pending: i64,
    child: Option<Child>,
}

impl Runner {
    fn busy(&mut self) -> bool {
        match &mut self.child {
            Some(c) => match c.try_wait() {
                Ok(None) => true,
                _ => {
                    self.child = None;
                    false
                }
            },
            None => false,
        }
    }

    fn flush(&mut self, dial: &Dial, verbose: bool) {
        if self.pending == 0 || self.busy() {
            return;
        }
        let steps = std::mem::take(&mut self.pending);
        let cmd = dial
            .command
            .replace("{delta}", &steps.to_string())
            .replace("{abs}", &steps.abs().to_string())
            .replace("{sign}", if steps < 0 { "-" } else { "+" });
        if verbose {
            log!("{}: {cmd}", dial.name);
        }
        let mut command = Command::new("sh");
        command.arg("-c").arg(&cmd).stdin(Stdio::null()).stdout(Stdio::null());
        // When installed setgid, commands must not inherit touchpad access:
        // drop the effective and saved group back to the user's real group.
        unsafe {
            command.pre_exec(|| {
                let gid = libc::getgid();
                if libc::setresgid(gid, gid, gid) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        match command.spawn()
        {
            Ok(c) => self.child = Some(c),
            Err(e) => log!("{}: failed to run command: {e}", dial.name),
        }
    }
}

enum Target {
    /// Not enough travel yet to pick an axis.
    Undecided { x: f64, y: f64 },
    /// No dial for this swipe; ignore it.
    Ignored,
    /// Driving dial `index`; `acc` is travel not yet turned into a step,
    /// `speed` the smoothed finger speed (units/ms), `last` the last event time.
    Dial { index: usize, acc: f64, speed: f64, last: u64 },
}

struct Swipe {
    fingers: i32,
    target: Target,
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut config_path: Option<PathBuf> = None;
    let mut verbose = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "-c" | "--config" => match args.next() {
                Some(p) => config_path = Some(p.into()),
                None => fail("--config needs a path"),
            },
            "-v" | "--verbose" => verbose = true,
            "--print-config" => {
                print!("{}", config::DEFAULT_CONFIG);
                return;
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            "-V" | "--version" => {
                println!("swipedial {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            other => fail(&format!("unknown argument '{other}'\n\n{USAGE}")),
        }
    }

    let (cfg, used) = Config::load(config_path.as_deref()).unwrap_or_else(|e| fail(&e));
    match &used {
        Some(p) => log!("config {}", p.display()),
        None => log!("no config file, using built-in defaults (4-finger vertical = volume)"),
    }
    if cfg.dials.is_empty() {
        fail("no [[dial]] entries in config");
    }

    let seat = std::env::var("XDG_SEAT").unwrap_or_else(|_| "seat0".into());
    let mut li = Libinput::new_with_udev(TouchpadsOnly { denied: false });
    if li.udev_assign_seat(&seat).is_err() {
        fail(&format!("could not assign libinput to {seat}"));
    }

    let mut runners: Vec<Runner> =
        cfg.dials.iter().map(|_| Runner { pending: 0, child: None }).collect();
    let mut swipe: Option<Swipe> = None;
    let mut touchpads = 0usize;
    let mut warned_none = false;

    loop {
        if let Err(e) = li.dispatch() {
            fail(&format!("libinput dispatch: {e}"));
        }

        for event in &mut li {
            match event {
                Event::Device(DeviceEvent::Added(e)) => {
                    touchpads += 1;
                    log!("touchpad: {}", e.device().name());
                }
                Event::Device(DeviceEvent::Removed(e)) => {
                    touchpads = touchpads.saturating_sub(1);
                    log!("touchpad removed: {}", e.device().name());
                }
                Event::Gesture(GestureEvent::Swipe(GestureSwipeEvent::Begin(b))) => {
                    swipe = Some(Swipe {
                        fingers: b.finger_count(),
                        target: Target::Undecided { x: 0.0, y: 0.0 },
                    });
                }
                Event::Gesture(GestureEvent::Swipe(GestureSwipeEvent::End(_))) => swipe = None,
                Event::Gesture(GestureEvent::Swipe(GestureSwipeEvent::Update(u))) => {
                    let Some(sw) = swipe.as_mut() else { continue };
                    let (dx, dy) = (u.dx_unaccelerated(), u.dy_unaccelerated());
                    let now = u.time_usec();
                    let (index, acc) = match &mut sw.target {
                        Target::Ignored => continue,
                        Target::Dial { index, acc, speed, last } => {
                            let d = &cfg.dials[*index];
                            let a = along(d, dx, dy);
                            let dt_ms = now.saturating_sub(*last) as f64 / 1000.0;
                            *last = now;
                            if dt_ms > 0.0 {
                                // Smooth over a few reports so one jittery
                                // frame doesn't spike the volume.
                                let inst = dx.hypot(dy) / dt_ms.max(1.0);
                                *speed = 0.6 * *speed + 0.4 * inst;
                            }
                            let gain = (1.0 + d.acceleration * *speed).min(d.max_gain);
                            if verbose {
                                log!("{}: speed {:.2} gain {:.2}", d.name, *speed, gain);
                            }
                            *acc += a * gain;
                            (*index, acc)
                        }
                        Target::Undecided { x, y } => {
                            *x += dx;
                            *y += dy;
                            let (x, y) = (*x, *y);
                            if x.abs().max(y.abs()) < cfg.lock_distance {
                                continue;
                            }
                            let axis =
                                if y.abs() >= x.abs() { Axis::Vertical } else { Axis::Horizontal };
                            let found = cfg
                                .dials
                                .iter()
                                .position(|d| d.fingers == sw.fingers && d.axis == axis);
                            if verbose {
                                let name = found.map_or("(no dial)", |i| cfg.dials[i].name.as_str());
                                log!("{}-finger {:?} swipe -> {name}", sw.fingers, axis);
                            }
                            sw.target = match found {
                                // The travel that picked the axis counts too.
                                Some(index) => Target::Dial {
                                    index,
                                    acc: along(&cfg.dials[index], x, y),
                                    speed: 0.0,
                                    last: now,
                                },
                                None => Target::Ignored,
                            };
                            match &mut sw.target {
                                Target::Dial { index, acc, .. } => (*index, acc),
                                _ => continue,
                            }
                        }
                    };
                    let d = &cfg.dials[index];
                    let steps = (*acc / d.distance).trunc();
                    if steps != 0.0 {
                        *acc -= steps * d.distance;
                        runners[index].pending += steps as i64;
                        runners[index].flush(d, verbose);
                    }
                }
                _ => {}
            }
        }

        for (r, d) in runners.iter_mut().zip(&cfg.dials) {
            r.flush(d, verbose);
        }

        if touchpads == 0 && !warned_none {
            warned_none = true;
            log!("no touchpad opened yet; waiting for one to appear");
        }

        // Sleep until input arrives. While steps are queued behind a running
        // command, also wake every 10ms to send them once it finishes.
        let waiting = runners.iter().any(|r| r.pending != 0);
        let mut pfd = libc::pollfd { fd: li.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let r = unsafe { libc::poll(&mut pfd, 1, if waiting { 10 } else { -1 }) };
        if r < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            fail(&format!("poll: {}", std::io::Error::last_os_error()));
        }
    }
}

/// Travel along the dial's axis; positive is up/right unless inverted.
fn along(d: &Dial, dx: f64, dy: f64) -> f64 {
    let v = match d.axis {
        Axis::Vertical => -dy,
        Axis::Horizontal => dx,
    };
    if d.invert {
        -v
    } else {
        v
    }
}

fn fail(msg: &str) -> ! {
    log!("{msg}");
    std::process::exit(1);
}
