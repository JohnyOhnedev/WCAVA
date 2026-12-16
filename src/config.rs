//! Configuration, color themes, and command-line parsing.
//!
//! Settings are merged in this order: built-in defaults, then the optional
//! TOML file at `%APPDATA%\winviz\config.toml`, then CLI flags.

use std::fs;
use std::path::{Path, PathBuf};

use clap::Parser;
use serde::Deserialize;

pub const DEFAULT_FPS: u32 = 60;
pub const DEFAULT_SENSITIVITY: f32 = 1.0;
pub const DEFAULT_GRAVITY: f32 = 1.4;
pub const DEFAULT_FREQ_MIN: f32 = 50.0;
pub const DEFAULT_FREQ_MAX: f32 = 16_000.0;
pub const DEFAULT_BAR_WIDTH: usize = 1;
pub const DEFAULT_BAR_GAP: usize = 1;
pub const DEFAULT_THEME: &str = "neon";

pub const FPS_MIN: u32 = 10;
pub const FPS_MAX: u32 = 144;
pub const BARS_MIN: usize = 1;
pub const BARS_MAX: usize = 1024;
pub const SENSITIVITY_MIN: f32 = 0.4;
pub const SENSITIVITY_MAX: f32 = 2.0;
pub const GRAVITY_MIN: f32 = 0.05;
pub const GRAVITY_MAX: f32 = 20.0;
pub const FREQ_MIN_LIMIT: f32 = 20.0;
pub const FREQ_MAX_LIMIT: f32 = 24_000.0;
pub const BAR_WIDTH_MIN: usize = 1;
pub const BAR_WIDTH_MAX: usize = 4;
pub const BAR_GAP_MIN: usize = 0;
pub const BAR_GAP_MAX: usize = 4;
pub const GRADIENT_MAX_STOPS: usize = 8;

/// Command-line options. Every flag overrides the value from the config file.
#[derive(Parser, Debug, Clone)]
#[command(
    name = "wcava",
    version,
    about = "Windows system-audio terminal spectrum visualizer",
    after_help = "Controls: q / Ctrl+C quit | Up/Down sensitivity | Left/Right theme | Space pause | b bar layout\nConfig: %APPDATA%\\winviz\\config.toml (optional)"
)]
pub struct Cli {
    /// Target refresh rate in frames per second (10-144)
    #[arg(long, value_name = "FPS")]
    pub fps: Option<u32>,

    /// Maximum number of bars; omit it to fit the terminal width
    #[arg(long, value_name = "COUNT")]
    pub bars: Option<usize>,

    /// Color theme name: neon, aurora, sunset, fire, ice, or custom
    #[arg(long, value_name = "NAME")]
    pub theme: Option<String>,

    /// Read settings from this TOML file instead of the default config path
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
}

/// 24-bit RGB color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Linear interpolation in sRGB space. `t` is clamped to `0.0..=1.0`.
    pub fn lerp(self, other: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        let mix = |a: u8, b: u8| -> u8 {
            (a as f32 + (b as f32 - a as f32) * t)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Self {
            r: mix(self.r, other.r),
            g: mix(self.g, other.g),
            b: mix(self.b, other.b),
        }
    }
}

/// A named list of gradient stops, ordered from the bottom to the top of the bars.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub name: String,
    pub stops: Vec<Rgb>,
}

impl Theme {
    /// Sample the gradient at `t` (0 = bottom of the bars, 1 = top).
    pub fn color_at(&self, t: f32) -> Rgb {
        match self.stops.as_slice() {
            [] => Rgb::new(255, 255, 255),
            [only] => *only,
            stops => {
                let scaled = t.clamp(0.0, 1.0) * (stops.len() - 1) as f32;
                let index = (scaled.floor() as usize).min(stops.len() - 2);
                let frac = scaled - index as f32;
                stops[index].lerp(stops[index + 1], frac)
            }
        }
    }
}

/// Built-in palettes. They are kept bright so they read well on dark terminals.
pub fn builtin_themes() -> Vec<Theme> {
    let theme = |name: &str, stops: &[(u8, u8, u8)]| Theme {
        name: name.to_string(),
        stops: stops.iter().map(|&(r, g, b)| Rgb::new(r, g, b)).collect(),
    };
    vec![
        theme(
            "neon",
            &[(0x00, 0xE5, 0xFF), (0x7A, 0x5C, 0xFF), (0xFF, 0x2B, 0xD6)],
        ),
        theme(
            "aurora",
            &[
                (0x45, 0xF3, 0xA5),
                (0x24, 0xD8, 0xF5),
                (0x4F, 0x7C, 0xFF),
                (0xC0, 0x4C, 0xFF),
            ],
        ),
        theme(
            "sunset",
            &[
                (0xFF, 0xE0, 0x66),
                (0xFF, 0xA1, 0x3B),
                (0xFF, 0x5E, 0x7E),
                (0xA6, 0x5C, 0xFF),
            ],
        ),
        theme(
            "fire",
            &[
                (0xFF, 0xF0, 0xA8),
                (0xFF, 0xC2, 0x47),
                (0xFF, 0x7A, 0x2F),
                (0xE8, 0x26, 0x3F),
            ],
        ),
        theme(
            "ice",
            &[
                (0xE8, 0xFB, 0xFF),
                (0x6F, 0xE3, 0xFF),
                (0x3E, 0x8B, 0xFF),
                (0x8B, 0x5C, 0xFF),
            ],
        ),
    ]
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// `None` means "fit the terminal width"; `Some(n)` caps the bar count at `n`.
    pub bars: Option<usize>,
    pub theme: String,
    /// Non-empty adds a `custom` theme built from these stops.
    pub gradient: Vec<Rgb>,
    pub fps: u32,
    pub sensitivity: f32,
    /// Fall speed in full bar heights per second.
    pub gravity: f32,
    pub freq_min: f32,
    pub freq_max: f32,
    pub bar_width: usize,
    pub bar_gap: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bars: None,
            theme: DEFAULT_THEME.to_string(),
            gradient: Vec::new(),
            fps: DEFAULT_FPS,
            sensitivity: DEFAULT_SENSITIVITY,
            gravity: DEFAULT_GRAVITY,
            freq_min: DEFAULT_FREQ_MIN,
            freq_max: DEFAULT_FREQ_MAX,
            bar_width: DEFAULT_BAR_WIDTH,
            bar_gap: DEFAULT_BAR_GAP,
        }
    }
}

impl Config {
    /// Built-in themes plus the optional `custom` theme from `gradient`.
    pub fn themes(&self) -> Vec<Theme> {
        let mut themes = builtin_themes();
        if !self.gradient.is_empty() {
            themes.push(Theme {
                name: "custom".to_string(),
                stops: self.gradient.clone(),
            });
        }
        themes
    }

    /// Index of the selected theme. The name was checked by `load`.
    pub fn theme_index(&self, themes: &[Theme]) -> usize {
        themes
            .iter()
            .position(|theme| theme.name.eq_ignore_ascii_case(&self.theme))
            .unwrap_or(0)
    }

    fn validate(&self) -> Result<(), String> {
        if !(FPS_MIN..=FPS_MAX).contains(&self.fps) {
            return Err(format!(
                "fps must be between {FPS_MIN} and {FPS_MAX} (got {})",
                self.fps
            ));
        }
        if let Some(bars) = self.bars {
            if !(BARS_MIN..=BARS_MAX).contains(&bars) {
                return Err(format!(
                    "bars must be between {BARS_MIN} and {BARS_MAX} (got {bars}); omit bars to fit the terminal automatically"
                ));
            }
        }
        if !self.sensitivity.is_finite()
            || !(SENSITIVITY_MIN..=SENSITIVITY_MAX).contains(&self.sensitivity)
        {
            return Err(format!(
                "sensitivity must be between {SENSITIVITY_MIN:.2} and {SENSITIVITY_MAX:.2} (got {})",
                self.sensitivity
            ));
        }
        if !self.gravity.is_finite() || !(GRAVITY_MIN..=GRAVITY_MAX).contains(&self.gravity) {
            return Err(format!(
                "gravity must be between {GRAVITY_MIN:.2} and {GRAVITY_MAX:.2} (got {})",
                self.gravity
            ));
        }
        if !self.freq_min.is_finite() || !self.freq_max.is_finite() {
            return Err("freq_min and freq_max must be finite numbers".to_string());
        }
        if self.freq_min < FREQ_MIN_LIMIT || self.freq_min >= FREQ_MAX_LIMIT {
            return Err(format!(
                "freq_min must be between {FREQ_MIN_LIMIT:.0} and {FREQ_MAX_LIMIT:.0} Hz (got {})",
                self.freq_min
            ));
        }
        if self.freq_max <= self.freq_min || self.freq_max > FREQ_MAX_LIMIT {
            return Err(format!(
                "freq_max must be greater than freq_min and at most {FREQ_MAX_LIMIT:.0} Hz (got {})",
                self.freq_max
            ));
        }
        if !(BAR_WIDTH_MIN..=BAR_WIDTH_MAX).contains(&self.bar_width) {
            return Err(format!(
                "bar_width must be between {BAR_WIDTH_MIN} and {BAR_WIDTH_MAX} cells (got {})",
                self.bar_width
            ));
        }
        if !(BAR_GAP_MIN..=BAR_GAP_MAX).contains(&self.bar_gap) {
            return Err(format!(
                "bar_gap must be between {BAR_GAP_MIN} and {BAR_GAP_MAX} cells (got {})",
                self.bar_gap
            ));
        }
        if self.gradient.len() > GRADIENT_MAX_STOPS {
            return Err(format!(
                "gradient can have at most {GRADIENT_MAX_STOPS} colors (got {})",
                self.gradient.len()
            ));
        }
        if self.theme.trim().is_empty() {
            return Err("theme must not be empty".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawConfig {
    bars: Option<usize>,
    fps: Option<u32>,
    theme: Option<String>,
    gradient: Option<Vec<String>>,
    sensitivity: Option<f32>,
    gravity: Option<f32>,
    freq_min: Option<f32>,
    freq_max: Option<f32>,
    bar_width: Option<usize>,
    bar_gap: Option<usize>,
}

/// `%APPDATA%\winviz\config.toml`, or `None` if `APPDATA` is not set.
pub fn default_config_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|value| !value.is_empty())
        .map(|base| PathBuf::from(base).join("winviz").join("config.toml"))
}

/// Parse `#RRGGBB` (the leading `#` is optional).
pub fn parse_hex_color(text: &str) -> Result<Rgb, String> {
    let trimmed = text.trim();
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "'{trimmed}' is not a hex color; use the form #RRGGBB, for example #00E5FF"
        ));
    }
    let parse = |range: std::ops::Range<usize>| -> Result<u8, String> {
        u8::from_str_radix(&hex[range], 16)
            .map_err(|_| format!("'{trimmed}' is not a hex color; use the form #RRGGBB"))
    };
    Ok(Rgb::new(parse(0..2)?, parse(2..4)?, parse(4..6)?))
}

/// Load the config file (if present), apply CLI overrides, and validate.
pub fn load(cli: &Cli) -> Result<Config, String> {
    let (text, source) = match &cli.config {
        Some(path) => {
            let text = fs::read_to_string(path)
                .map_err(|err| format!("Could not read config file {}: {err}", path.display()))?;
            (Some(text), Some(path.clone()))
        }
        None => match default_config_path() {
            Some(path) if path.is_file() => {
                let text = fs::read_to_string(&path).map_err(|err| {
                    format!("Could not read config file {}: {err}", path.display())
                })?;
                (Some(text), Some(path))
            }
            _ => (None, None),
        },
    };
    assemble(text.as_deref(), source.as_deref(), cli)
}

fn assemble(text: Option<&str>, source: Option<&Path>, cli: &Cli) -> Result<Config, String> {
    let mut config = Config::default();
    let source_label = || {
        source
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "config".to_string())
    };

    if let Some(text) = text {
        let raw: RawConfig = toml::from_str(text)
            .map_err(|err| format!("Invalid config file {}: {err}", source_label()))?;

        if let Some(value) = raw.bars {
            config.bars = Some(value);
        }
        if let Some(value) = raw.fps {
            config.fps = value;
        }
        if let Some(value) = raw.theme {
            config.theme = value;
        }
        if let Some(value) = raw.sensitivity {
            config.sensitivity = value;
        }
        if let Some(value) = raw.gravity {
            config.gravity = value;
        }
        if let Some(value) = raw.freq_min {
            config.freq_min = value;
        }
        if let Some(value) = raw.freq_max {
            config.freq_max = value;
        }
        if let Some(value) = raw.bar_width {
            config.bar_width = value;
        }
        if let Some(value) = raw.bar_gap {
            config.bar_gap = value;
        }
        if let Some(colors) = raw.gradient {
            let mut parsed = Vec::with_capacity(colors.len());
            for (index, color) in colors.iter().enumerate() {
                parsed.push(parse_hex_color(color).map_err(|err| {
                    format!(
                        "Invalid config file {}: gradient[{index}]: {err}",
                        source_label()
                    )
                })?);
            }
            config.gradient = parsed;
        }
    }

    // CLI flags override the config file.
    if let Some(fps) = cli.fps {
        config.fps = fps;
    }
    if let Some(bars) = cli.bars {
        config.bars = Some(bars);
    }
    if let Some(theme) = &cli.theme {
        config.theme = theme.clone();
    }

    config.validate()?;

    let themes = config.themes();
    let selected = themes
        .iter()
        .find(|theme| theme.name.eq_ignore_ascii_case(config.theme.trim()))
        .ok_or_else(|| {
            let names = themes
                .iter()
                .map(|theme| theme.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "Unknown theme '{}'. Available themes: {names}.",
                config.theme
            )
        })?;
    config.theme = selected.name.clone();

    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_cli() -> Cli {
        Cli {
            fps: None,
            bars: None,
            theme: None,
            config: None,
        }
    }

    #[test]
    fn defaults_work_without_a_config_file() {
        let config = assemble(None, None, &empty_cli()).expect("defaults should be valid");
        assert_eq!(config.fps, 60);
        assert_eq!(config.bars, None);
        assert_eq!(config.theme, "neon");
        assert_eq!(config.freq_min, 50.0);
        assert_eq!(config.freq_max, 16_000.0);
        assert_eq!(config.bar_width, 1);
        assert_eq!(config.bar_gap, 1);
        assert_eq!(config.themes().len(), 5);
    }

    #[test]
    fn config_file_is_parsed_and_cli_overrides_it() {
        let text = r##"
            fps = 30
            bars = 48
            theme = "aurora"
            gradient = ["#112233", "#aabbcc"]
            sensitivity = 1.25
            gravity = 2.0
            freq_min = 40.0
            freq_max = 12000.0
            bar_width = 2
            bar_gap = 0
        "##;
        let config = assemble(Some(text), None, &empty_cli()).expect("config should parse");
        assert_eq!(config.fps, 30);
        assert_eq!(config.bars, Some(48));
        assert_eq!(config.theme, "aurora");
        assert_eq!(
            config.gradient,
            vec![Rgb::new(0x11, 0x22, 0x33), Rgb::new(0xAA, 0xBB, 0xCC)]
        );
        assert_eq!(config.bar_width, 2);
        assert_eq!(config.bar_gap, 0);
        assert_eq!(config.themes().len(), 6);

        let cli = Cli {
            fps: Some(90),
            bars: Some(32),
            theme: Some("CUSTOM".to_string()),
            config: None,
        };
        let config = assemble(Some(text), None, &cli).expect("CLI override should parse");
        assert_eq!(config.fps, 90);
        assert_eq!(config.bars, Some(32));
        assert_eq!(config.theme, "custom");
    }

    #[test]
    fn unknown_fields_and_bad_values_are_rejected() {
        assert!(assemble(Some("unknown_setting = 1"), None, &empty_cli()).is_err());
        assert!(assemble(Some("bars = 0"), None, &empty_cli()).is_err());
        assert!(assemble(Some("fps = 500"), None, &empty_cli()).is_err());
        assert!(
            assemble(
                Some("freq_min = 900.0\nfreq_max = 800.0"),
                None,
                &empty_cli()
            )
            .is_err()
        );
        assert!(assemble(Some("gradient = [\"#12\"]"), None, &empty_cli()).is_err());
        assert!(assemble(Some("theme = \"missing\""), None, &empty_cli()).is_err());
    }

    #[test]
    fn gradient_interpolates_between_stops() {
        let theme = Theme {
            name: "test".to_string(),
            stops: vec![Rgb::new(0, 0, 0), Rgb::new(255, 255, 255)],
        };
        assert_eq!(theme.color_at(0.0), Rgb::new(0, 0, 0));
        assert_eq!(theme.color_at(0.5), Rgb::new(128, 128, 128));
        assert_eq!(theme.color_at(1.0), Rgb::new(255, 255, 255));
        assert_eq!(parse_hex_color("#00e5ff"), Ok(Rgb::new(0, 229, 255)));
        assert_eq!(parse_hex_color("FF2BD6"), Ok(Rgb::new(255, 43, 214)));
    }
}
