//! swipedial — continuous touchpad swipe gestures for Linux.
//!
//! Opens touchpads (and only touchpads) through libinput, follows multi-finger
//! swipes as they move, and turns finger travel into steps for a command such
//! as a volume change. Also runs a command on a four-finger tap.

mod config;

use config::{Axis, Config, Dial};
use input::event::gesture::{
    GestureEventCoordinates, GestureEventTrait, GestureSwipeEvent as Swipe,
};
use input::event::{DeviceEvent, Event, EventTrait, GestureEvent};
use input::{Libinput, LibinputInterface};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

const USAGE: &str = "\
usage: swipedial [-c <config>] [-v] [--print-config]

  -c, --config <path>   config file (default: ~/.config/swipedial/config.toml)
  -v, --verbose         log gestures, taps and commands
      --print-config    print the example config";

/// Travel (libinput units, ~40 per mm) before a swipe commits to an axis.
const LOCK_DISTANCE: f64 = 25.0;
/// Cap for the speed multiplier.
const MAX_GAIN: f64 = 16.0;
/// Longest touch that counts as a tap.
const TAP_MS: u64 = 300;
/// Touchpads (iptsd in particular) sometimes drop a finger for a frame:
/// libinput then ends the gesture and starts one with fewer fingers, and the
/// kernel briefly reports no fingers. A contact back within this is the same.
const DROPOUT_US: u64 = 300_000;

static VERBOSE: AtomicBool = AtomicBool::new(false);

macro_rules! log {
    ($($arg:tt)*) => { eprintln!("swipedial: {}", format_args!($($arg)*)) };
}
macro_rules! vlog {
    ($($arg:tt)*) => { if VERBOSE.load(Relaxed) { log!($($arg)*) } };
}

fn fail(msg: &str) -> ! {
    log!("{msg}");
    std::process::exit(1);
}

// ---- Device access ----

/// Opens touchpads only, and read-only: every other input device is refused
/// before it is touched, so swipedial never reads keyboards even when it could.
struct TouchpadsOnly {
    warned: bool,
}

fn is_touchpad(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false };
    udev::Device::from_devnum(udev::DeviceType::Character, meta.rdev())
        .is_ok_and(|d| d.property_value("ID_INPUT_TOUCHPAD").is_some_and(|v| v == "1"))
}

fn open_touchpad(path: &Path, flags: i32) -> io::Result<File> {
    OpenOptions::new().custom_flags(flags & !libc::O_ACCMODE).read(true).open(path)
}

impl LibinputInterface for TouchpadsOnly {
    fn open_restricted(&mut self, path: &Path, flags: i32) -> Result<OwnedFd, i32> {
        if !is_touchpad(path) {
            return Err(libc::ENODEV);
        }
        open_touchpad(path, flags).map(OwnedFd::from).map_err(|e| {
            if e.kind() == ErrorKind::PermissionDenied && !std::mem::replace(&mut self.warned, true)
            {
                log!("permission denied opening {} — run install.sh (see README)", path.display());
            }
            e.raw_os_error().unwrap_or(libc::EIO)
        })
    }

    fn close_restricted(&mut self, fd: OwnedFd) {
        drop(File::from(fd));
    }
}

// ---- Commands ----

/// Starts `sh -c cmd`. When installed setgid, the command must not inherit
/// touchpad access, so it drops back to the user's real group.
fn spawn_shell(cmd: &str) -> io::Result<Child> {
    vlog!("run: {cmd}");
    let mut command = Command::new("sh");
    command.arg("-c").arg(cmd).stdin(Stdio::null()).stdout(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            let gid = libc::getgid();
            match libc::setresgid(gid, gid, gid) {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        });
    }
    command.spawn()
}

fn running(c: &mut Child) -> bool {
    matches!(c.try_wait(), Ok(None))
}

/// Runs a dial's command, merging steps that arrive while the previous run is
/// still going so a slow command never lags behind the fingers.
#[derive(Default)]
struct Runner {
    pending: i64,
    child: Option<Child>,
}

impl Runner {
    fn flush(&mut self, dial: &Dial) {
        if self.pending == 0 || self.child.as_mut().is_some_and(running) {
            return;
        }
        let steps = std::mem::take(&mut self.pending);
        let cmd = dial
            .command
            .replace("{abs}", &steps.abs().to_string())
            .replace("{sign}", if steps < 0 { "-" } else { "+" });
        self.child = spawn_shell(&cmd).map_err(|e| log!("{cmd}: {e}")).ok();
    }
}

// ---- Swipes → dials ----

enum Target {
    /// Not enough travel yet to pick an axis.
    Undecided { x: f64, y: f64 },
    /// No dial for this swipe.
    Ignored,
    /// Driving dial `index`: `acc` is travel not yet turned into a step,
    /// `speed` the smoothed finger speed (units/ms), `last` the last event time.
    Dial { index: usize, acc: f64, speed: f64, last: u64 },
}

struct Gesture {
    fingers: i32,
    start: u64,
    target: Target,
}

impl Gesture {
    /// Starts a swipe, or resumes the one that just ended if this is it
    /// coming back with a finger missing.
    fn begin(fingers: i32, time: u64, prev: Option<(u64, Gesture)>) -> Gesture {
        if let Some((ended, mut g)) = prev {
            if fingers < g.fingers && time.saturating_sub(ended) <= DROPOUT_US {
                vlog!("{fingers}-finger swipe begins, continuing {}-finger swipe", g.fingers);
                if let Target::Dial { last, .. } = &mut g.target {
                    *last = time;
                }
                return g;
            }
        }
        vlog!("{fingers}-finger swipe begins");
        Gesture { fingers, start: time, target: Target::Undecided { x: 0.0, y: 0.0 } }
    }

    fn motion(&mut self, cfg: &Config, runners: &mut [Runner], (dx, dy): (f64, f64), now: u64) {
        match &mut self.target {
            Target::Ignored => {}
            Target::Dial { index, acc, speed, last } => {
                let d = &cfg.dials[*index];
                let dt_ms = now.saturating_sub(*last) as f64 / 1000.0;
                *last = now;
                if dt_ms > 0.0 {
                    // Smooth so one jittery frame doesn't spike the value.
                    *speed = 0.5 * *speed + 0.5 * dx.hypot(dy) / dt_ms.max(1.0);
                }
                vlog!("speed {:.2} gain {:.2}", *speed, gain(d, *speed));
                *acc += along(d, dx, dy) * gain(d, *speed);
                emit(d, &mut runners[*index], acc);
            }
            Target::Undecided { x, y } => {
                (*x, *y) = (*x + dx, *y + dy);
                let (x, y) = (*x, *y);
                if x.abs().max(y.abs()) < LOCK_DISTANCE {
                    return;
                }
                let axis = if y.abs() >= x.abs() { Axis::Vertical } else { Axis::Horizontal };
                let found =
                    cfg.dials.iter().position(|d| d.fingers == self.fingers && d.axis == axis);
                vlog!(
                    "{}-finger {axis:?} swipe{}",
                    self.fingers,
                    if found.is_some() { "" } else { " (no dial)" }
                );
                self.target = match found {
                    // Quick swipes may give only a few reports after this, so
                    // start from the speed of the opening travel instead of
                    // ramping up from zero, and count that travel too.
                    Some(index) => {
                        let d = &cfg.dials[index];
                        let speed =
                            x.hypot(y) / (now.saturating_sub(self.start) as f64 / 1000.0).max(1.0);
                        vlog!("opening speed {speed:.2} gain {:.2}", gain(d, speed));
                        let mut acc = along(d, x, y) * gain(d, speed);
                        emit(d, &mut runners[index], &mut acc);
                        Target::Dial { index, acc, speed, last: now }
                    }
                    None => Target::Ignored,
                };
            }
        }
    }
}

/// Turns whole steps of `acc` into pending steps for the dial's runner.
fn emit(d: &Dial, runner: &mut Runner, acc: &mut f64) {
    let steps = (*acc / d.distance).trunc();
    if steps != 0.0 {
        *acc -= steps * d.distance;
        runner.pending += steps as i64;
        runner.flush(d);
    }
}

fn gain(d: &Dial, speed: f64) -> f64 {
    (1.0 + d.acceleration * speed).min(MAX_GAIN)
}

/// Travel along the dial's axis; positive is up/right.
fn along(d: &Dial, dx: f64, dy: f64) -> f64 {
    if d.axis == Axis::Vertical {
        -dy
    } else {
        dx
    }
}

// ---- Taps ----

/// Watches one touchpad's raw evdev stream for four-finger taps. libinput
/// only reports taps of up to three fingers (as clicks), but the kernel says
/// how many fingers are down with BTN_TOOL_{FINGER..QUINTTAP}.
struct TapPad {
    sysname: String,
    file: File,
    /// Which BTN_TOOL_* (index = finger count) are set.
    tools: [bool; 6],
    /// Current touch: start time (µs) and most fingers seen.
    touch: Option<(u64, u8)>,
    /// The touch became a swipe, or is a tap flickering back.
    spoiled: bool,
    last_tap: Option<u64>,
}

fn tool_fingers(code: u16) -> Option<usize> {
    match code {
        0x145 => Some(1), // BTN_TOOL_FINGER
        0x14d => Some(2), // BTN_TOOL_DOUBLETAP
        0x14e => Some(3), // BTN_TOOL_TRIPLETAP
        0x14f => Some(4), // BTN_TOOL_QUADTAP
        0x148 => Some(5), // BTN_TOOL_QUINTTAP
        _ => None,
    }
}

impl TapPad {
    fn new(sysname: &str, file: File) -> TapPad {
        TapPad {
            sysname: sysname.into(),
            file,
            tools: [false; 6],
            touch: None,
            spoiled: false,
            last_tap: None,
        }
    }

    /// Reads everything available; returns how many taps it saw.
    /// Err means the device is gone.
    fn read(&mut self) -> io::Result<usize> {
        const SIZE: usize = size_of::<libc::input_event>();
        let mut buf = [0u8; SIZE * 64];
        let mut taps = 0;
        loop {
            let n = match self.file.read(&mut buf) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(taps),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            for chunk in buf[..n].as_chunks::<SIZE>().0 {
                let ev: libc::input_event =
                    unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast()) };
                match (ev.type_, ev.code) {
                    // EV_KEY
                    (1, code) => {
                        tool_fingers(code).into_iter().for_each(|f| self.tools[f] = ev.value != 0)
                    }
                    // EV_SYN / SYN_REPORT: end of a frame
                    (0, 0) => {
                        let now = ev.time.tv_sec as u64 * 1_000_000 + ev.time.tv_usec as u64;
                        taps += self.frame(now) as usize;
                    }
                    _ => {}
                }
            }
        }
    }

    /// End of an evdev frame at `now` (µs): true when a tap just finished.
    fn frame(&mut self, now: u64) -> bool {
        let fingers = (1..=5).rev().find(|&f| self.tools[f]).unwrap_or(0) as u8;
        match (fingers, self.touch) {
            (0, None) => false,
            (0, Some((start, most))) => {
                self.touch = None;
                let tap = most == 4 && !self.spoiled && now.saturating_sub(start) / 1000 <= TAP_MS;
                if tap {
                    self.last_tap = Some(now);
                }
                tap
            }
            // Fingers landing right after a tap are that tap flickering back.
            (f, None) => {
                self.touch = Some((now, f));
                self.spoiled = self.last_tap.is_some_and(|t| now.saturating_sub(t) <= DROPOUT_US);
                false
            }
            (f, Some((start, most))) => {
                self.touch = Some((start, most.max(f)));
                false
            }
        }
    }
}

// ---- Main loop ----

fn parse_args() -> Option<PathBuf> {
    let mut args = std::env::args().skip(1);
    let mut config_path = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "-c" | "--config" => {
                config_path =
                    Some(args.next().unwrap_or_else(|| fail("--config needs a path")).into())
            }
            "-v" | "--verbose" => VERBOSE.store(true, Relaxed),
            "--print-config" => {
                print!("{}", config::DEFAULT_CONFIG);
                std::process::exit(0);
            }
            _ => fail(&format!("unknown argument '{a}'\n\n{USAGE}")),
        }
    }
    config_path
}

fn main() {
    let config_path = parse_args();
    let (cfg, used) = Config::load(config_path.as_deref()).unwrap_or_else(|e| fail(&e));
    match &used {
        Some(p) => log!("config {}", p.display()),
        None => log!("no config file, using built-in defaults (4-finger vertical = volume)"),
    }

    let seat = std::env::var("XDG_SEAT").unwrap_or_else(|_| "seat0".into());
    let mut li = Libinput::new_with_udev(TouchpadsOnly { warned: false });
    if li.udev_assign_seat(&seat).is_err() {
        fail(&format!("could not assign libinput to {seat}"));
    }

    let mut runners: Vec<Runner> = cfg.dials.iter().map(|_| Runner::default()).collect();
    let mut gesture: Option<Gesture> = None;
    let mut ended: Option<(u64, Gesture)> = None;
    let mut pads: Vec<TapPad> = Vec::new();
    let mut tap_children: Vec<Child> = Vec::new();
    let mut fds: Vec<libc::pollfd> = Vec::new();

    loop {
        if let Err(e) = li.dispatch() {
            fail(&format!("libinput dispatch: {e}"));
        }

        let mut began = false;
        for event in &mut li {
            match event {
                Event::Device(DeviceEvent::Added(e)) => {
                    let name = e.device().sysname().to_string();
                    log!("touchpad: {}", e.device().name());
                    if cfg.tap.is_some() {
                        let path = Path::new("/dev/input").join(&name);
                        match open_touchpad(&path, libc::O_NONBLOCK | libc::O_CLOEXEC) {
                            Ok(file) => pads.push(TapPad::new(&name, file)),
                            Err(e) => log!("taps: cannot open {name}: {e}"),
                        }
                    }
                }
                Event::Device(DeviceEvent::Removed(e)) => {
                    pads.retain(|p| p.sysname != e.device().sysname());
                    log!("touchpad removed: {}", e.device().name());
                }
                Event::Gesture(GestureEvent::Swipe(Swipe::Begin(e))) => {
                    began = true;
                    gesture = Some(Gesture::begin(e.finger_count(), e.time_usec(), ended.take()));
                }
                Event::Gesture(GestureEvent::Swipe(Swipe::Update(e))) => {
                    if let Some(g) = gesture.as_mut() {
                        g.motion(
                            &cfg,
                            &mut runners,
                            (e.dx_unaccelerated(), e.dy_unaccelerated()),
                            e.time_usec(),
                        );
                    }
                }
                Event::Gesture(GestureEvent::Swipe(Swipe::End(e))) => {
                    vlog!("swipe ends");
                    ended = gesture.take().map(|g| (e.time_usec(), g));
                }
                _ => {}
            }
        }

        // Raw touches are read after libinput, so a swipe that began in this
        // batch already marks the touch as "not a tap". Only pads the last
        // poll reported (readable, or gone) need a read.
        pads.retain_mut(|p| {
            p.spoiled |= began && p.touch.is_some();
            let fd = p.file.as_raw_fd();
            if !fds.iter().any(|f| f.fd == fd && f.revents != 0) {
                return true;
            }
            let Ok(taps) = p.read() else { return false };
            for _ in 0..taps {
                let cmd = cfg.tap.as_deref().unwrap_or_default();
                match spawn_shell(cmd) {
                    Ok(c) => tap_children.push(c),
                    Err(e) => log!("{cmd}: {e}"),
                }
            }
            true
        });
        tap_children.retain_mut(running);

        for (r, d) in runners.iter_mut().zip(&cfg.dials) {
            r.flush(d);
        }

        // Sleep until input arrives; while steps wait behind a running
        // command, also wake every 10ms to send them once it finishes.
        let timeout = if runners.iter().any(|r| r.pending != 0) { 10 } else { -1 };
        let poll_fd = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        fds.clear();
        fds.push(poll_fd(li.as_raw_fd()));
        fds.extend(pads.iter().map(|p| poll_fd(p.file.as_raw_fd())));
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0
            && io::Error::last_os_error().kind() != ErrorKind::Interrupted
        {
            fail(&format!("poll: {}", io::Error::last_os_error()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plays touch frames (fingers, ms) on a fresh pad; returns the frames
    /// that finished a tap.
    fn taps(frames: &[(usize, u64)]) -> Vec<usize> {
        let mut p = TapPad::new("test", File::open("/dev/null").unwrap());
        (0..frames.len())
            .filter(|&i| {
                let (f, ms) = frames[i];
                p.tools = [false; 6];
                p.tools[f] = f > 0;
                p.frame(ms * 1000)
            })
            .collect()
    }

    #[test]
    fn four_finger_taps() {
        // Fingers land and lift one by one: a tap.
        assert_eq!(taps(&[(1, 0), (2, 10), (4, 20), (3, 60), (1, 70), (0, 100)]), [5]);
        // Holding too long, or 3 or 5 fingers: not a tap.
        assert_eq!(taps(&[(4, 0), (0, 500)]), []);
        assert_eq!(taps(&[(3, 0), (0, 100)]), []);
        assert_eq!(taps(&[(5, 0), (0, 100)]), []);
        // Contact flickering back 20 ms after a tap is the same tap; a second
        // tap well after counts.
        assert_eq!(taps(&[(4, 0), (0, 80), (4, 100), (0, 180), (4, 1000), (0, 1080)]), [1, 5]);
    }

    #[test]
    fn swipe_cancels_tap() {
        let mut p = TapPad::new("test", File::open("/dev/null").unwrap());
        p.tools[4] = true;
        p.frame(0);
        p.spoiled = true; // what main does when a swipe begins
        p.tools[4] = false;
        assert!(!p.frame(100_000));
    }

    #[test]
    fn dropped_finger_continues_swipe() {
        let g = |fingers, target| Some((1_000_000, Gesture { fingers, start: 0, target }));
        let dial = || Target::Dial { index: 0, acc: 3.0, speed: 1.0, last: 0 };
        // 3 fingers 100 ms after a 4-finger swipe: same swipe, travel kept.
        let r = Gesture::begin(3, 1_100_000, g(4, dial()));
        assert!(
            r.fingers == 4
                && matches!(r.target, Target::Dial { index: 0, acc: 3.0, last: 1_100_000, .. })
        );
        // Too late, or more fingers: a new swipe.
        assert_eq!(Gesture::begin(3, 1_500_000, g(4, dial())).fingers, 3);
        assert_eq!(Gesture::begin(5, 1_100_000, g(4, dial())).fingers, 5);
        // A 4-finger swipe that hadn't picked a dial yet continues undecided.
        let r = Gesture::begin(3, 1_050_000, g(4, Target::Undecided { x: 5.0, y: 0.0 }));
        assert!(r.fingers == 4 && matches!(r.target, Target::Undecided { x: 5.0, .. }));
    }
}
