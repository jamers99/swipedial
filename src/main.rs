//! swipedial — continuous touchpad swipe gestures for Linux.
//!
//! Opens touchpads (and only touchpads) through libinput, follows multi-finger
//! swipes as they move, and turns finger travel into steps for a command such
//! as a volume change. Also turns 4/5-finger taps into commands.

mod config;

use config::{Axis, Config, Dial, Tap};
use input::event::gesture::{
    GestureEventCoordinates, GestureEventTrait, GesturePinchEvent, GestureSwipeEvent,
};
use input::event::{DeviceEvent, Event, EventTrait, GestureEvent};
use input::{Libinput, LibinputInterface};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

const USAGE: &str = "\
usage: swipedial [options]

Continuous touchpad swipe gestures via libinput.

options:
  -c, --config <path>   config file (default: ~/.config/swipedial/config.toml)
  -v, --verbose         log gestures, taps and commands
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

/// Read-only, whatever libinput asks for: following gestures never needs to
/// write to a touchpad, and the setgid install grants read only.
fn open_touchpad(path: &Path, extra_flags: i32) -> std::io::Result<File> {
    OpenOptions::new()
        .custom_flags(extra_flags & !libc::O_ACCMODE)
        .read(true)
        .open(path)
}

impl LibinputInterface for TouchpadsOnly {
    fn open_restricted(&mut self, path: &Path, flags: i32) -> Result<OwnedFd, i32> {
        if !is_touchpad(path) {
            return Err(libc::ENODEV);
        }
        open_touchpad(path, flags).map(OwnedFd::from).map_err(|e| {
            if e.kind() == std::io::ErrorKind::PermissionDenied && !self.denied {
                self.denied = true;
                log!("permission denied opening {} — run install.sh (see README)", path.display());
            }
            e.raw_os_error().unwrap_or(libc::EIO)
        })
    }

    fn close_restricted(&mut self, fd: OwnedFd) {
        drop(File::from(fd));
    }
}

/// Starts `sh -c cmd`. When installed setgid, the command must not inherit
/// touchpad access, so it drops the effective and saved group back to the
/// user's real group.
fn spawn_shell(cmd: &str) -> std::io::Result<Child> {
    let mut command = Command::new("sh");
    command.arg("-c").arg(cmd).stdin(Stdio::null()).stdout(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            let gid = libc::getgid();
            if libc::setresgid(gid, gid, gid) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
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
        match spawn_shell(&cmd) {
            Ok(c) => self.child = Some(c),
            Err(e) => log!("{}: failed to run command: {e}", dial.name),
        }
    }
}

enum Target {
    /// Not enough travel yet to pick an axis.
    Undecided { x: f64, y: f64 },
    /// No dial for this gesture; ignore it.
    Ignored,
    /// Driving dial `index`; `acc` is travel not yet turned into a step,
    /// `speed` the smoothed finger speed (units/ms), `last` the last event time.
    Dial { index: usize, acc: f64, speed: f64, last: u64 },
}

/// A multi-finger gesture in progress. libinput calls it a swipe or, when the
/// fingers spread or close a little on the way, a pinch; both carry the
/// movement of the fingers' centre, so both drive dials.
struct Gesture {
    fingers: i32,
    /// When the gesture began (libinput µs).
    start: u64,
    target: Target,
}

/// How a gesture ended, so the next one can continue it.
struct Ended {
    time: u64,
    fingers: i32,
    target: Option<usize>,
    speed: f64,
}

/// A gesture that starts with fewer fingers this soon after another ended is
/// the same swipe: touchpads (iptsd in particular) sometimes drop or jump one
/// finger for a frame, and libinput then ends the gesture and starts a new
/// one with the remaining fingers.
const CONTINUE_US: u64 = 300_000;

fn begin(fingers: i32, time: u64, prev: &Option<Ended>, verbose: bool, kind: &str) -> Gesture {
    if let Some(p) = prev {
        if fingers < p.fingers && time.saturating_sub(p.time) <= CONTINUE_US {
            if verbose {
                log!("{fingers}-finger {kind} begins, continuing {}-finger gesture", p.fingers);
            }
            let mut g = Gesture::new(p.fingers, time);
            if let Some(index) = p.target {
                g.target = Target::Dial { index, acc: 0.0, speed: p.speed, last: time };
            }
            return g;
        }
    }
    if verbose {
        log!("{fingers}-finger {kind} begins");
    }
    Gesture::new(fingers, time)
}

impl Gesture {
    fn new(fingers: i32, start: u64) -> Gesture {
        Gesture { fingers, start, target: Target::Undecided { x: 0.0, y: 0.0 } }
    }

    fn motion(
        &mut self,
        cfg: &Config,
        runners: &mut [Runner],
        (dx, dy): (f64, f64),
        now: u64,
        verbose: bool,
    ) {
        let (index, acc) = match &mut self.target {
            Target::Ignored => return,
            Target::Dial { index, acc, speed, last } => {
                let d = &cfg.dials[*index];
                let dt_ms = now.saturating_sub(*last) as f64 / 1000.0;
                *last = now;
                if dt_ms > 0.0 {
                    // Smooth over a few reports so one jittery frame doesn't
                    // spike the value.
                    let inst = dx.hypot(dy) / dt_ms.max(1.0);
                    *speed = 0.5 * *speed + 0.5 * inst;
                }
                let gain = gain(d, *speed);
                if verbose {
                    log!("{}: speed {:.2} gain {:.2}", d.name, *speed, gain);
                }
                *acc += along(d, dx, dy) * gain;
                (*index, acc)
            }
            Target::Undecided { x, y } => {
                *x += dx;
                *y += dy;
                let (x, y) = (*x, *y);
                if x.abs().max(y.abs()) < cfg.lock_distance {
                    return;
                }
                let axis = if y.abs() >= x.abs() { Axis::Vertical } else { Axis::Horizontal };
                let fingers = self.fingers;
                let found =
                    cfg.dials.iter().position(|d| d.fingers == fingers && d.axis == axis);
                if verbose {
                    let name = found.map_or("(no dial)", |i| cfg.dials[i].name.as_str());
                    log!("{fingers}-finger {axis:?} -> {name}");
                }
                self.target = match found {
                    Some(index) => {
                        // Quick swipes may give only a few reports after
                        // this, so start from the speed of the opening travel
                        // rather than ramping up from zero, and count that
                        // travel (with its gain) too.
                        let d = &cfg.dials[index];
                        let ms = (now.saturating_sub(self.start) as f64 / 1000.0).max(1.0);
                        let speed = x.hypot(y) / ms;
                        if verbose {
                            log!("{}: opening speed {:.2} gain {:.2}", d.name, speed, gain(d, speed));
                        }
                        Target::Dial { index, acc: along(d, x, y) * gain(d, speed), speed, last: now }
                    }
                    None => Target::Ignored,
                };
                match &mut self.target {
                    Target::Dial { index, acc, .. } => (*index, acc),
                    _ => return,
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
}

/// Watches one touchpad's raw evdev stream for multi-finger taps. libinput
/// only reports taps of up to three fingers (as clicks), but the kernel says
/// how many fingers are down with BTN_TOOL_{FINGER..QUINTTAP}.
struct TapPad {
    sysname: String,
    file: File,
    /// Device units per mm on X and Y, for the movement limit.
    res: (f64, f64),
    /// Which BTN_TOOL_* (1-5 fingers) are currently set.
    tools: [bool; 6],
    /// Latest ABS_X/ABS_Y (the position of one of the fingers).
    pos: (i32, i32),
    /// Current touch: when the first finger landed and the most fingers seen.
    since: Option<Instant>,
    most: u8,
    /// Finger count and position at the last change of finger count; movement
    /// is measured from here, so a different finger taking over ABS_X/Y as
    /// fingers land or lift doesn't count as movement.
    last_fingers: u8,
    anchor: (i32, i32),
    /// The touch moved or became a gesture, so it is not a tap.
    spoiled: bool,
}

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const BTN_TOOL_FINGER: u16 = 0x145;
const BTN_TOOL_QUINTTAP: u16 = 0x148;
const BTN_TOOL_DOUBLETAP: u16 = 0x14d;
const BTN_TOOL_TRIPLETAP: u16 = 0x14e;
const BTN_TOOL_QUADTAP: u16 = 0x14f;
/// Finger travel (mm) beyond which a touch is no longer a tap.
const TAP_MOVE_MM: f64 = 5.0;
/// Taps closer together than this count once.
const TAP_DEBOUNCE_MS: u128 = 350;

fn tool_fingers(code: u16) -> Option<usize> {
    match code {
        BTN_TOOL_FINGER => Some(1),
        BTN_TOOL_DOUBLETAP => Some(2),
        BTN_TOOL_TRIPLETAP => Some(3),
        BTN_TOOL_QUADTAP => Some(4),
        BTN_TOOL_QUINTTAP => Some(5),
        _ => None,
    }
}

/// Units per mm for an absolute axis (EVIOCGABS). Falls back to 2% of the
/// axis range per mm when the device reports no resolution.
fn axis_resolution(file: &File, code: u16) -> f64 {
    let mut info: libc::input_absinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::input_absinfo>() as libc::c_ulong;
    // _IOR('E', 0x40 + code, struct input_absinfo)
    let req = (2 << 30) | (size << 16) | ((b'E' as libc::c_ulong) << 8) | (0x40 + code as libc::c_ulong);
    let ok = unsafe { libc::ioctl(file.as_raw_fd(), req as _, &mut info) } == 0;
    if ok && info.resolution > 0 {
        info.resolution as f64
    } else if ok && info.maximum > info.minimum {
        (info.maximum - info.minimum) as f64 / 50.0
    } else {
        10.0
    }
}

impl TapPad {
    fn open(sysname: &str) -> std::io::Result<TapPad> {
        let path = Path::new("/dev/input").join(sysname);
        let file = open_touchpad(&path, libc::O_NONBLOCK | libc::O_CLOEXEC)?;
        let res = (axis_resolution(&file, ABS_X), axis_resolution(&file, ABS_Y));
        Ok(TapPad {
            sysname: sysname.to_string(),
            file,
            res,
            tools: [false; 6],
            pos: (0, 0),
            since: None,
            most: 0,
            last_fingers: 0,
            anchor: (0, 0),
            spoiled: false,
        })
    }

    /// Reads everything available; returns the finger count of each tap seen.
    /// Err means the device is gone.
    fn read(&mut self, taps: &[Tap], verbose: bool) -> std::io::Result<Vec<u8>> {
        const SIZE: usize = std::mem::size_of::<libc::input_event>();
        let mut buf = [0u8; SIZE * 64];
        let mut found = Vec::new();
        loop {
            let n = match self.file.read(&mut buf) {
                Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(found),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            for chunk in buf[..n].as_chunks::<SIZE>().0 {
                let ev: libc::input_event =
                    unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast()) };
                match (ev.type_, ev.code) {
                    (EV_KEY, code) => {
                        if let Some(f) = tool_fingers(code) {
                            self.tools[f] = ev.value != 0;
                        }
                    }
                    (EV_ABS, ABS_X) => self.pos.0 = ev.value,
                    (EV_ABS, ABS_Y) => self.pos.1 = ev.value,
                    (EV_SYN, 0) => {
                        if let Some(f) = self.frame(taps, verbose) {
                            found.push(f);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// End of an evdev frame: update the touch, and report a tap when the
    /// last finger lifts.
    fn frame(&mut self, taps: &[Tap], verbose: bool) -> Option<u8> {
        let fingers = (1..=5).rev().find(|&f| self.tools[f]).unwrap_or(0) as u8;
        if fingers != self.last_fingers {
            self.last_fingers = fingers;
            self.anchor = self.pos;
        } else if fingers > 0 {
            let dx = (self.pos.0 - self.anchor.0) as f64 / self.res.0;
            let dy = (self.pos.1 - self.anchor.1) as f64 / self.res.1;
            if dx.hypot(dy) > TAP_MOVE_MM {
                self.spoiled = true;
            }
        }
        match (fingers, self.since) {
            (0, None) => None,
            (0, Some(start)) => {
                self.since = None;
                let ms = start.elapsed().as_millis() as u64;
                let most = self.most;
                if verbose && taps.iter().any(|t| t.fingers == most) {
                    let why = if self.spoiled { "moved or swiped" } else { "still" };
                    log!("{most}-finger touch on {}: {ms} ms, {why}", self.sysname);
                }
                if self.spoiled {
                    return None;
                }
                taps.iter().any(|t| t.fingers == most && ms <= t.max_ms).then_some(most)
            }
            (f, None) => {
                self.since = Some(Instant::now());
                self.most = f;
                self.spoiled = false;
                None
            }
            (f, Some(_)) => {
                self.most = self.most.max(f);
                None
            }
        }
    }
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

    let seat = std::env::var("XDG_SEAT").unwrap_or_else(|_| "seat0".into());
    let mut li = Libinput::new_with_udev(TouchpadsOnly { denied: false });
    if li.udev_assign_seat(&seat).is_err() {
        fail(&format!("could not assign libinput to {seat}"));
    }

    let mut runners: Vec<Runner> =
        cfg.dials.iter().map(|_| Runner { pending: 0, child: None }).collect();
    let mut gesture: Option<Gesture> = None;
    let mut ended: Option<Ended> = None;
    let mut last_tap: Option<Instant> = None;
    let mut pads: Vec<TapPad> = Vec::new();
    let mut tap_children: Vec<Child> = Vec::new();
    let mut touchpads = 0usize;
    let mut warned_none = false;

    loop {
        if let Err(e) = li.dispatch() {
            fail(&format!("libinput dispatch: {e}"));
        }

        let mut began = false;
        for event in &mut li {
            match event {
                Event::Device(DeviceEvent::Added(e)) => {
                    let dev = e.device();
                    touchpads += 1;
                    log!("touchpad: {}", dev.name());
                    if !cfg.taps.is_empty() {
                        match TapPad::open(dev.sysname()) {
                            Ok(pad) => pads.push(pad),
                            Err(e) => log!("taps: cannot open {}: {e}", dev.sysname()),
                        }
                    }
                }
                Event::Device(DeviceEvent::Removed(e)) => {
                    let dev = e.device();
                    touchpads = touchpads.saturating_sub(1);
                    pads.retain(|p| p.sysname != dev.sysname());
                    log!("touchpad removed: {}", dev.name());
                }
                Event::Gesture(GestureEvent::Swipe(GestureSwipeEvent::Begin(b))) => {
                    began = true;
                    gesture = Some(begin(b.finger_count(), b.time_usec(), &ended, verbose, "swipe"));
                }
                Event::Gesture(GestureEvent::Pinch(GesturePinchEvent::Begin(b))) => {
                    began = true;
                    gesture = Some(begin(b.finger_count(), b.time_usec(), &ended, verbose, "pinch"));
                }
                Event::Gesture(GestureEvent::Swipe(GestureSwipeEvent::Update(u))) => {
                    if let Some(g) = gesture.as_mut() {
                        let delta = (u.dx_unaccelerated(), u.dy_unaccelerated());
                        g.motion(&cfg, &mut runners, delta, u.time_usec(), verbose);
                    }
                }
                Event::Gesture(GestureEvent::Pinch(GesturePinchEvent::Update(u))) => {
                    if let Some(g) = gesture.as_mut() {
                        let delta = (u.dx_unaccelerated(), u.dy_unaccelerated());
                        g.motion(&cfg, &mut runners, delta, u.time_usec(), verbose);
                    }
                }
                Event::Gesture(GestureEvent::Swipe(GestureSwipeEvent::End(e))) => {
                    ended = end(gesture.take(), e.time_usec(), verbose);
                }
                Event::Gesture(GestureEvent::Pinch(GesturePinchEvent::End(e))) => {
                    ended = end(gesture.take(), e.time_usec(), verbose);
                }
                _ => {}
            }
        }

        // Read raw touches after libinput, so a swipe that began in this
        // batch already marks the touch as "not a tap".
        let mut i = 0;
        while i < pads.len() {
            if began && pads[i].since.is_some() {
                pads[i].spoiled = true;
            }
            match pads[i].read(&cfg.taps, verbose) {
                Ok(found) => {
                    for fingers in found {
                        // A touchpad that drops every finger for one frame
                        // would otherwise turn one tap into two.
                        if last_tap.is_some_and(|t| t.elapsed().as_millis() < TAP_DEBOUNCE_MS) {
                            if verbose {
                                log!("{fingers}-finger tap ignored (too soon after the last)");
                            }
                            continue;
                        }
                        last_tap = Some(Instant::now());
                        for t in cfg.taps.iter().filter(|t| t.fingers == fingers) {
                            if verbose {
                                log!("{fingers}-finger tap -> {}: {}", t.name, t.command);
                            }
                            match spawn_shell(&t.command) {
                                Ok(c) => tap_children.push(c),
                                Err(e) => log!("{}: failed to run command: {e}", t.name),
                            }
                        }
                    }
                    i += 1;
                }
                Err(_) => {
                    pads.remove(i);
                }
            }
        }
        tap_children.retain_mut(|c| matches!(c.try_wait(), Ok(None)));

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
        let mut fds = vec![libc::pollfd { fd: li.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        fds.extend(pads.iter().map(|p| libc::pollfd {
            fd: p.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }));
        let timeout = if waiting { 10 } else { -1 };
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if r < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            fail(&format!("poll: {}", std::io::Error::last_os_error()));
        }
    }
}

fn end(g: Option<Gesture>, time: u64, verbose: bool) -> Option<Ended> {
    if verbose {
        log!("gesture ends");
    }
    let g = g?;
    let (target, speed) = match g.target {
        Target::Dial { index, speed, .. } => (Some(index), speed),
        _ => (None, 0.0),
    };
    Some(Ended { time, fingers: g.fingers, target, speed })
}

/// Speed multiplier for a dial at `speed` units/ms.
fn gain(d: &Dial, speed: f64) -> f64 {
    (1.0 + d.acceleration * speed).min(d.max_gain)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn pad() -> TapPad {
        TapPad {
            sysname: "test".into(),
            file: File::open("/dev/null").unwrap(),
            res: (10.0, 10.0),
            tools: [false; 6],
            pos: (0, 0),
            since: None,
            most: 0,
            last_fingers: 0,
            anchor: (0, 0),
            spoiled: false,
        }
    }

    fn taps() -> Vec<Tap> {
        vec![Tap { name: "pp".into(), fingers: 4, max_ms: 300, command: "true".into() }]
    }

    /// Sets the finger count (and position) and ends a frame.
    fn step(p: &mut TapPad, fingers: usize, pos: (i32, i32), t: &[Tap]) -> Option<u8> {
        p.tools = [false; 6];
        if fingers > 0 {
            p.tools[fingers] = true;
        }
        p.pos = pos;
        p.frame(t, false)
    }

    #[test]
    fn four_finger_tap_fires() {
        let (t, mut p) = (taps(), pad());
        for f in [1, 2, 4, 4, 3, 1] {
            assert_eq!(step(&mut p, f, (100, 100), &t), None);
        }
        assert_eq!(step(&mut p, 0, (100, 100), &t), Some(4));
    }

    #[test]
    fn finger_handover_is_not_movement() {
        let (t, mut p) = (taps(), pad());
        step(&mut p, 4, (100, 100), &t);
        // A different finger takes over ABS_X as one lifts: a jump, not movement.
        step(&mut p, 3, (400, 100), &t);
        assert_eq!(step(&mut p, 0, (400, 100), &t), Some(4));
    }

    #[test]
    fn movement_spoils_tap() {
        let (t, mut p) = (taps(), pad());
        step(&mut p, 4, (100, 100), &t);
        step(&mut p, 4, (100, 170), &t); // 7 mm at 10 units/mm
        assert_eq!(step(&mut p, 0, (100, 170), &t), None);
    }

    #[test]
    fn gesture_spoils_tap() {
        let (t, mut p) = (taps(), pad());
        step(&mut p, 4, (100, 100), &t);
        p.spoiled = true; // what main does when a swipe begins
        assert_eq!(step(&mut p, 0, (100, 100), &t), None);
    }

    #[test]
    fn long_touch_and_wrong_count_ignored() {
        let (t, mut p) = (taps(), pad());
        step(&mut p, 4, (100, 100), &t);
        p.since = Some(Instant::now() - std::time::Duration::from_millis(500));
        assert_eq!(step(&mut p, 0, (100, 100), &t), None);
        step(&mut p, 3, (100, 100), &t);
        assert_eq!(step(&mut p, 0, (100, 100), &t), None);
        step(&mut p, 5, (100, 100), &t);
        assert_eq!(step(&mut p, 0, (100, 100), &t), None);
    }

    #[test]
    fn dropped_finger_continues_gesture() {
        let prev = Some(Ended { time: 1_000_000, fingers: 4, target: Some(0), speed: 1.0 });
        // 3 fingers 100 ms later: same swipe, still on dial 0.
        let g = begin(3, 1_100_000, &prev, false, "swipe");
        assert_eq!(g.fingers, 4);
        assert!(matches!(g.target, Target::Dial { index: 0, .. }));
        // Too late, or more fingers: a new gesture.
        assert_eq!(begin(3, 1_500_000, &prev, false, "swipe").fingers, 3);
        assert_eq!(begin(5, 1_100_000, &prev, false, "swipe").fingers, 5);
        // Previous 4-finger gesture never picked a dial: keep 4 fingers, undecided.
        let prev = Some(Ended { time: 1_000_000, fingers: 4, target: None, speed: 0.0 });
        let g = begin(3, 1_050_000, &prev, false, "swipe");
        assert_eq!(g.fingers, 4);
        assert!(matches!(g.target, Target::Undecided { .. }));
    }
}
