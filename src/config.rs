use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, rename = "dial")]
    pub dials: Vec<Dial>,
    /// Shell command for a four-finger tap.
    pub tap: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Axis {
    Vertical,
    Horizontal,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dial {
    pub fingers: i32,
    pub axis: Axis,
    /// Travel (libinput units, ~40 per mm) per step.
    #[serde(default = "default_distance")]
    pub distance: f64,
    /// Travel counts 1 + acceleration × speed (units/ms) times.
    #[serde(default = "default_acceleration")]
    pub acceleration: f64,
    /// Shell command; {abs} and {sign} are replaced with the step count.
    pub command: String,
}

fn default_distance() -> f64 {
    25.0
}
fn default_acceleration() -> f64 {
    0.6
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
        let src = used.as_ref().map_or("built-in config".into(), |p| p.display().to_string());
        let cfg: Config = toml::from_str(&text).map_err(|e| format!("{src}: {e}"))?;
        for d in &cfg.dials {
            if !(3..=5).contains(&d.fingers) || d.distance <= 0.0 || d.acceleration < 0.0 {
                return Err(format!(
                    "{src}: dial needs fingers 3-5, distance > 0, acceleration >= 0"
                ));
            }
        }
        if cfg.dials.is_empty() && cfg.tap.is_none() {
            return Err(format!("{src}: no [[dial]] or tap"));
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
