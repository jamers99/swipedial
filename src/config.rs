use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Travel (libinput units, ~1000 per inch) before a swipe commits to an axis.
    #[serde(default = "default_lock_distance")]
    pub lock_distance: f64,
    #[serde(default, rename = "dial")]
    pub dials: Vec<Dial>,
    #[serde(default, rename = "tap")]
    pub taps: Vec<Tap>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tap {
    #[serde(default)]
    pub name: String,
    pub fingers: u8,
    /// Longest touch, first finger down to last finger up, that counts as a tap.
    #[serde(default = "default_tap_ms")]
    pub max_ms: u64,
    /// Shell command to run on the tap.
    pub command: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Axis {
    Vertical,
    Horizontal,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dial {
    #[serde(default)]
    pub name: String,
    pub fingers: i32,
    pub axis: Axis,
    /// Travel (libinput units, ~1000 per inch) per step.
    #[serde(default = "default_distance")]
    pub distance: f64,
    /// Speed sensitivity: travel is multiplied by 1 + acceleration × speed
    /// (speed in units per ms, ~1-5 for a normal swipe). 0 = linear.
    #[serde(default = "default_acceleration")]
    pub acceleration: f64,
    /// Upper bound for that multiplier.
    #[serde(default = "default_max_gain")]
    pub max_gain: f64,
    /// Up/right is positive by default; set to flip.
    #[serde(default)]
    pub invert: bool,
    /// Shell command; {delta} {abs} {sign} are replaced with the step count.
    pub command: String,
}

fn default_lock_distance() -> f64 {
    25.0
}
fn default_distance() -> f64 {
    25.0
}
fn default_acceleration() -> f64 {
    0.6
}
fn default_max_gain() -> f64 {
    8.0
}
fn default_tap_ms() -> u64 {
    300
}

pub const DEFAULT_CONFIG: &str = include_str!("../config.example.toml");

impl Config {
    pub fn load(explicit: Option<&Path>) -> Result<(Config, Option<PathBuf>), String> {
        let path = explicit.map(Path::to_path_buf).or_else(default_path);
        let (text, used) = match &path {
            Some(p) if p.exists() => (
                std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?,
                Some(p.clone()),
            ),
            Some(p) if explicit.is_some() => return Err(format!("{}: not found", p.display())),
            _ => (DEFAULT_CONFIG.to_string(), None),
        };
        let cfg: Config = toml::from_str(&text).map_err(|e| {
            let src = used
                .as_ref()
                .map_or("built-in config".into(), |p| p.display().to_string());
            format!("{src}: {e}")
        })?;
        for d in &cfg.dials {
            if d.fingers < 3 || d.fingers > 5 {
                return Err(format!(
                    "dial '{}': fingers must be 3-5 (libinput swipes)",
                    d.name
                ));
            }
            if d.acceleration < 0.0 || d.max_gain < 1.0 {
                return Err(format!(
                    "dial '{}': acceleration must be >= 0, max_gain >= 1",
                    d.name
                ));
            }
            if d.distance <= 0.0 {
                return Err(format!("dial '{}': distance must be positive", d.name));
            }
        }
        for t in &cfg.taps {
            // libinput already turns 1-3 finger taps into clicks.
            if t.fingers < 4 || t.fingers > 5 {
                return Err(format!("tap '{}': fingers must be 4 or 5", t.name));
            }
        }
        if cfg.dials.is_empty() && cfg.taps.is_empty() {
            return Err("no [[dial]] or [[tap]] entries in config".into());
        }
        Ok((cfg, used))
    }
}

fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("swipedial/config.toml"))
}
