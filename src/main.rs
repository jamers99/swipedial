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
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let Ok(dev) = udev::Device::from_devnum(udev::DeviceType::Character, meta.rdev()) else {
        return false;
    };
    dev.property_value("ID_INPUT_TOUCHPAD")
        .is_some_and(|v| v == "1")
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

/// Starts `sh -c cmd`. When installed setgid, the command must not inherit
/// touchpad access, so it drops the effective and saved group back to the
/// user's real group.
fn spawn_shell(cmd: &str) -> std::io::Result<Child> {
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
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
    fn flush(&mut self, dial: &Dial, verbose: bool) {
        if self.pending == 0 || self.child.as_mut().is_some_and(running) {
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
        self.child = spawn_shell(&cmd)
            .map_err(|e| log!("{}: failed to run command: {e}", dial.name))
            .ok();
    }
}

enum Target {
    /// Not enough travel yet to pick an axis.
    Undecided { x: f64, y: f64 },
    /// No dial for this gesture; ignore it.
    Ignored,
    /// Driving dial `index`; `acc` is travel not yet turned into a step,
    /// `speed` the smoothed finger speed (units/ms), `last` the last event time.
    Dial {
        index: usize,
        acc: f64,
        speed: f64,
        last: u64,
    },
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

/// Touchpads (iptsd in particular) sometimes drop or jump a finger for a
/// frame. libinput then ends the gesture and starts a new one with the
/// remaining fingers, and the kernel briefly reports no fingers at all. A
/// contact that resumes within this window is the same contact.
const DROPOUT_US: u64 = 300_000;

/// Starts a gesture, or resumes the one that just ended if this is it
/// coming back with a finger missing.
fn begin(fingers: i32, time: u64, prev: Option<(u64, Gesture)>, verbose: bool) -> Gesture {
    if let Some((ended, mut g)) = prev {
        if fingers < g.fingers && time.saturating_sub(ended) <= DROPOUT_US {
            if verbose {
                log!(
                    "{fingers}-finger gesture begins, continuing {}-finger gesture",
                    g.fingers
                );
            }
            if let Target::Dial { last, .. } = &mut g.target {
                *last = time;
            }
            return g;
        }
    }
    if verbose {
        log!("{fingers}-finger gesture begins");
    }
    Gesture {
        fingers,
        start: time,
        target: Target::Undecided { x: 0.0, y: 0.0 },
    }
}

impl Gesture {
    fn motion(
        &mut self,
        cfg: &Config,
        runners: &mut [Runner],
        (dx, dy): (f64, f64),
        now: u64,
        verbose: bool,
    ) {
        match &mut self.target {
            Target::Ignored => {}
            Target::Dial {
                index,
                acc,
                speed,
                last,
            } => {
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
                emit(cfg, runners, *index, acc, verbose);
            }
            Target::Undecided { x, y } => {
                *x += dx;
                *y += dy;
                let (x, y) = (*x, *y);
                if x.abs().max(y.abs()) < cfg.lock_distance {
                    return;
                }
                let axis = if y.abs() >= x.abs() {
                    Axis::Vertical
                } else {
                    Axis::Horizontal
                };
                let fingers = self.fingers;
                let found = cfg
                    .dials
                    .iter()
                    .position(|d| d.fingers == fingers && d.axis == axis);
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
                            log!(
                                "{}: opening speed {:.2} gain {:.2}",
                                d.name,
                                speed,
                                gain(d, speed)
                            );
                        }
                        let mut acc = along(d, x, y) * gain(d, speed);
                        emit(cfg, runners, index, &mut acc, verbose);
                        Target::Dial {
                            index,
                            acc,
                            speed,
                            last: now,
                        }
                    }
                    None => Target::Ignored,
                };
            }
        }
    }
}

/// Turns whole steps of `acc` into pending steps for dial `index`.
fn emit(cfg: &Config, runners: &mut [Runner], index: usize, acc: &mut f64, verbose: bool) {
    let d = &cfg.dials[index];
    let steps = (*acc / d.distance).trunc();
    if steps != 0.0 {
        *acc -= steps * d.distance;
        runners[index].pending += steps as i64;
        runners[index].flush(d, verbose);
    }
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

/// The parts of a swipe or pinch event that drive dials.
enum Phase {
    Begin(i32),
    Update(f64, f64),
    End,
}

fn phase(event: &GestureEvent) -> Option<(Phase, u64)> {
    Some(match event {
        GestureEvent::Swipe(GestureSwipeEvent::Begin(e)) => {
            (Phase::Begin(e.finger_count()), e.time_usec())
        }
        GestureEvent::Pinch(GesturePinchEvent::Begin(e)) => {
            (Phase::Begin(e.finger_count()), e.time_usec())
        }
        GestureEvent::Swipe(GestureSwipeEvent::Update(e)) => (
            Phase::Update(e.dx_unaccelerated(), e.dy_unaccelerated()),
            e.time_usec(),
        ),
        GestureEvent::Pinch(GesturePinchEvent::Update(e)) => (
            Phase::Update(e.dx_unaccelerated(), e.dy_unaccelerated()),
            e.time_usec(),
        ),
        GestureEvent::Swipe(GestureSwipeEvent::End(e)) => (Phase::End, e.time_usec()),
        GestureEvent::Pinch(GesturePinchEvent::End(e)) => (Phase::End, e.time_usec()),
        _ => return None,
    })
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
    /// Current touch: when the first finger landed (µs) and the most fingers.
    touch: Option<(u64, u8)>,
    /// Finger count and position at the last change of finger count; movement
    /// is measured from here, so a different finger taking over ABS_X/Y as
    /// fingers land or lift doesn't count as movement.
    last_fingers: u8,
    anchor: (i32, i32),
    /// The touch moved, became a gesture, or is a tap flickering back.
    spoiled: bool,
    /// When the last tap fired (µs).
    last_tap: Option<u64>,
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

/// Units per mm for an absolute axis. Falls back to 2% of the axis range per
/// mm when the device reports no resolution.
fn axis_resolution(file: &File, code: u16) -> f64 {
    let mut info: libc::input_absinfo = unsafe { std::mem::zeroed() };
    let req = libc::_IOR::<libc::input_absinfo>(b'E' as u32, 0x40 + code as u32);
    let ok = unsafe { libc::ioctl(file.as_raw_fd(), req, &mut info) } == 0;
    if ok && info.resolution > 0 {
        info.resolution as f64
    } else if ok && info.maximum > info.minimum {
        (info.maximum - info.minimum) as f64 / 50.0
    } else {
        10.0
    }
}

impl TapPad {
    fn new(sysname: &str, file: File, res: (f64, f64)) -> TapPad {
        TapPad {
            sysname: sysname.to_string(),
            file,
            res,
            tools: [false; 6],
            pos: (0, 0),
            touch: None,
            last_fingers: 0,
            anchor: (0, 0),
            spoiled: false,
            last_tap: None,
        }
    }

    fn open(sysname: &str) -> std::io::Result<TapPad> {
        let path = Path::new("/dev/input").join(sysname);
        let file = open_touchpad(&path, libc::O_NONBLOCK | libc::O_CLOEXEC)?;
        let res = (axis_resolution(&file, ABS_X), axis_resolution(&file, ABS_Y));
        Ok(TapPad::new(sysname, file, res))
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
                        let now = ev.time.tv_sec as u64 * 1_000_000 + ev.time.tv_usec as u64;
                        found.extend(self.frame(taps, now, verbose));
                    }
                    _ => {}
                }
            }
        }
    }

    /// End of an evdev frame at `now` (µs): update the touch, and report a
    /// tap when the last finger lifts.
    fn frame(&mut self, taps: &[Tap], now: u64, verbose: bool) -> Option<u8> {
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
        match (fingers, self.touch) {
            (0, None) => None,
            (0, Some((start, most))) => {
                self.touch = None;
                let ms = now.saturating_sub(start) / 1000;
                if verbose && taps.iter().any(|t| t.fingers == most) {
                    let why = if self.spoiled {
                        "moved, swiped or a dropout"
                    } else {
                        "still"
                    };
                    log!("{most}-finger touch on {}: {ms} ms, {why}", self.sysname);
                }
                let tap = !self.spoiled && taps.iter().any(|t| t.fingers == most && ms <= t.max_ms);
                if tap {
                    self.last_tap = Some(now);
                }
                tap.then_some(most)
            }
            (f, None) => {
                self.touch = Some((now, f));
                // Fingers landing right after a tap are that tap's contact
                // flickering back, not a second tap.
                self.spoiled = self
                    .last_tap
                    .is_some_and(|t| now.saturating_sub(t) <= DROPOUT_US);
                None
            }
            (f, Some((start, most))) => {
                self.touch = Some((start, most.max(f)));
                None
            }
        }
    }
}

/// Runs the commands of every tap configured for `fingers`.
fn fire_taps(cfg: &Config, fingers: u8, children: &mut Vec<Child>, verbose: bool) {
    for t in cfg.taps.iter().filter(|t| t.fingers == fingers) {
        if verbose {
            log!("{fingers}-finger tap -> {}: {}", t.name, t.command);
        }
        match spawn_shell(&t.command) {
            Ok(c) => children.push(c),
            Err(e) => log!("{}: failed to run command: {e}", t.name),
        }
    }
}

fn parse_args() -> (Option<PathBuf>, bool) {
    let mut args = std::env::args().skip(1);
    let mut config_path = None;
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
                std::process::exit(0);
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("swipedial {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => fail(&format!("unknown argument '{other}'\n\n{USAGE}")),
        }
    }
    (config_path, verbose)
}

fn main() {
    let (config_path, verbose) = parse_args();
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

    let mut runners: Vec<Runner> = cfg.dials.iter().map(|_| Runner::default()).collect();
    let mut gesture: Option<Gesture> = None;
    let mut ended: Option<(u64, Gesture)> = None;
    let mut pads: Vec<TapPad> = Vec::new();
    let mut tap_children: Vec<Child> = Vec::new();
    let mut fds: Vec<libc::pollfd> = Vec::new();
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
                Event::Gesture(g) => match phase(&g) {
                    Some((Phase::Begin(fingers), time)) => {
                        began = true;
                        gesture = Some(begin(fingers, time, ended.take(), verbose));
                    }
                    Some((Phase::Update(dx, dy), time)) => {
                        if let Some(g) = gesture.as_mut() {
                            g.motion(&cfg, &mut runners, (dx, dy), time, verbose);
                        }
                    }
                    Some((Phase::End, time)) => {
                        if verbose {
                            log!("gesture ends");
                        }
                        ended = gesture.take().map(|g| (time, g));
                    }
                    None => {}
                },
                _ => {}
            }
        }

        // Read raw touches after libinput, so a swipe that began in this
        // batch already marks the touch as "not a tap". Only pads the last
        // poll reported (readable, or gone) need a read.
        pads.retain_mut(|p| {
            if began && p.touch.is_some() {
                p.spoiled = true;
            }
            let fd = p.file.as_raw_fd();
            if !fds.iter().any(|f| f.fd == fd && f.revents != 0) {
                return true;
            }
            match p.read(&cfg.taps, verbose) {
                Ok(found) => {
                    for fingers in found {
                        fire_taps(&cfg, fingers, &mut tap_children, verbose);
                    }
                    true
                }
                Err(_) => false,
            }
        });
        tap_children.retain_mut(running);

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
        fds.clear();
        fds.push(libc::pollfd {
            fd: li.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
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

fn fail(msg: &str) -> ! {
    log!("{msg}");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad() -> TapPad {
        TapPad::new("test", File::open("/dev/null").unwrap(), (10.0, 10.0))
    }

    fn taps() -> Vec<Tap> {
        vec![Tap {
            name: "pp".into(),
            fingers: 4,
            max_ms: 300,
            command: "true".into(),
        }]
    }

    /// Sets the finger count and position, and ends a frame at `ms`.
    fn step(p: &mut TapPad, fingers: usize, pos: (i32, i32), ms: u64, t: &[Tap]) -> Option<u8> {
        p.tools = [false; 6];
        if fingers > 0 {
            p.tools[fingers] = true;
        }
        p.pos = pos;
        p.frame(t, ms * 1000, false)
    }

    #[test]
    fn four_finger_tap_fires() {
        let (t, mut p) = (taps(), pad());
        for (i, f) in [1, 2, 4, 4, 3, 1].into_iter().enumerate() {
            assert_eq!(step(&mut p, f, (100, 100), 10 * i as u64, &t), None);
        }
        assert_eq!(step(&mut p, 0, (100, 100), 100, &t), Some(4));
    }

    #[test]
    fn finger_handover_is_not_movement() {
        let (t, mut p) = (taps(), pad());
        step(&mut p, 4, (100, 100), 0, &t);
        // A different finger takes over ABS_X as one lifts: a jump, not movement.
        step(&mut p, 3, (400, 100), 50, &t);
        assert_eq!(step(&mut p, 0, (400, 100), 100, &t), Some(4));
    }

    #[test]
    fn movement_spoils_tap() {
        let (t, mut p) = (taps(), pad());
        step(&mut p, 4, (100, 100), 0, &t);
        step(&mut p, 4, (100, 170), 50, &t); // 7 mm at 10 units/mm
        assert_eq!(step(&mut p, 0, (100, 170), 100, &t), None);
    }

    #[test]
    fn gesture_spoils_tap() {
        let (t, mut p) = (taps(), pad());
        step(&mut p, 4, (100, 100), 0, &t);
        p.spoiled = true; // what main does when a swipe begins
        assert_eq!(step(&mut p, 0, (100, 100), 100, &t), None);
    }

    #[test]
    fn long_touch_and_wrong_count_ignored() {
        let (t, mut p) = (taps(), pad());
        step(&mut p, 4, (100, 100), 0, &t);
        assert_eq!(step(&mut p, 0, (100, 100), 500, &t), None);
        step(&mut p, 3, (100, 100), 1000, &t);
        assert_eq!(step(&mut p, 0, (100, 100), 1100, &t), None);
        step(&mut p, 5, (100, 100), 2000, &t);
        assert_eq!(step(&mut p, 0, (100, 100), 2100, &t), None);
    }

    #[test]
    fn tap_dropout_counts_once() {
        let (t, mut p) = (taps(), pad());
        step(&mut p, 4, (100, 100), 0, &t);
        assert_eq!(step(&mut p, 0, (100, 100), 80, &t), Some(4));
        // Contact flickers back 20 ms later: same tap.
        step(&mut p, 4, (100, 100), 100, &t);
        assert_eq!(step(&mut p, 0, (100, 100), 180, &t), None);
        // A real second tap well after.
        step(&mut p, 4, (100, 100), 1000, &t);
        assert_eq!(step(&mut p, 0, (100, 100), 1080, &t), Some(4));
    }

    fn gesture(fingers: i32, target: Target) -> Gesture {
        Gesture {
            fingers,
            start: 0,
            target,
        }
    }

    #[test]
    fn dropped_finger_continues_gesture() {
        let dial = || Target::Dial {
            index: 0,
            acc: 3.0,
            speed: 1.0,
            last: 0,
        };
        // 3 fingers 100 ms later: same swipe, still on dial 0, travel kept.
        let g = begin(3, 1_100_000, Some((1_000_000, gesture(4, dial()))), false);
        assert_eq!(g.fingers, 4);
        assert!(matches!(
            g.target,
            Target::Dial {
                index: 0,
                acc: 3.0,
                last: 1_100_000,
                ..
            }
        ));
        // Too late, or more fingers: a new gesture.
        assert_eq!(
            begin(3, 1_500_000, Some((1_000_000, gesture(4, dial()))), false).fingers,
            3
        );
        assert_eq!(
            begin(5, 1_100_000, Some((1_000_000, gesture(4, dial()))), false).fingers,
            5
        );
        // Previous 4-finger gesture never picked a dial: keep it, undecided.
        let undecided = Target::Undecided { x: 5.0, y: 0.0 };
        let g = begin(
            3,
            1_050_000,
            Some((1_000_000, gesture(4, undecided))),
            false,
        );
        assert_eq!(g.fingers, 4);
        assert!(matches!(g.target, Target::Undecided { x: 5.0, .. }));
    }
}
