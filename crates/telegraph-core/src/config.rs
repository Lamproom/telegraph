//! `~/.config/telegraph/config.toml`. Every key is optional; an empty or
//! missing file gives a working setup whose timeouts are the ones the
//! swaync config it replaces used (5, 10 and 20 seconds).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub popups: PopupsConfig,
    pub dnd: DndConfig,
    pub share: ShareConfig,
    pub history: HistoryConfig,
    pub bar: BarConfig,
    pub drawer: DrawerConfig,
    pub theme: ThemeConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct PopupsConfig {
    /// Seconds a popup stays when its app leaves the timeout to the server,
    /// by urgency. 0 keeps it until you answer it.
    pub timeout_low: u32,
    pub timeout_normal: u32,
    pub timeout_critical: u32,
    /// Honor an app that asks for a popup that never expires
    /// (`expire_timeout` 0). Off, those get the urgency's timeout too.
    pub sticky: bool,
    /// Most popups on screen; older ones leave it for the drawer.
    pub max: usize,
    /// Width in logical pixels, and the gap to the screen's top right
    /// corner.
    pub width: i32,
    pub margin_top: i32,
    pub margin_right: i32,
    /// The size of an app icon or picture in a popup.
    pub icon_size: i32,
}

impl Default for PopupsConfig {
    fn default() -> Self {
        PopupsConfig {
            timeout_low: 5,
            timeout_normal: 10,
            timeout_critical: 20,
            sticky: true,
            max: 5,
            width: 400,
            margin_top: 10,
            margin_right: 10,
            icon_size: 48,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DndConfig {
    /// While do not disturb is on, critical notifications still pop up.
    pub critical: bool,
}

impl Default for DndConfig {
    fn default() -> Self {
        DndConfig { critical: true }
    }
}

/// Automatic quiet while the screen is shared or recorded. It is not do not
/// disturb: it comes and goes with the share and never touches that switch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ShareConfig {
    /// Hold popups while the screen is shared.
    pub quiet: bool,
    /// Critical notifications still pop up during a share.
    pub critical: bool,
}

impl Default for ShareConfig {
    fn default() -> Self {
        ShareConfig {
            quiet: true,
            critical: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryConfig {
    /// Days the history keeps a notification, open or not.
    pub keep_days: u32,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        HistoryConfig { keep_days: 30 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct BarConfig {
    /// The layer-shell namespace of the bar surface, used to find its edge.
    pub namespace: String,
    /// Show the unread count beside the bell glyph.
    pub show_count: bool,
}

impl Default for BarConfig {
    fn default() -> Self {
        BarConfig {
            namespace: "waybar".into(),
            show_count: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DrawerConfig {
    /// The panel's width, its most height as a share of the screen, and the
    /// gap it keeps from the bar.
    pub width: f64,
    pub max_height: f64,
    pub gap: f64,
}

impl Default for DrawerConfig {
    fn default() -> Self {
        DrawerConfig {
            width: 440.0,
            max_height: 0.8,
            gap: 8.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeConfig {
    /// The font family for the drawer and the popups; the suite's when
    /// unset.
    pub font: Option<String>,
}

impl Config {
    pub fn parse(text: &str) -> Result<Config, String> {
        toml::from_str(text).map_err(|e| e.to_string().trim().replace('\n', " "))
    }

    /// The config and, when the file is broken, why (the defaults are used).
    pub fn load() -> (Config, Option<String>) {
        let path = crate::paths::config_file();
        match std::fs::read_to_string(&path) {
            Ok(text) => match Config::parse(&text) {
                Ok(c) => (c, None),
                Err(e) => (Config::default(), Some(format!("{}: {e}", path.display()))),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Config::default(), None),
            Err(e) => (
                Config::default(),
                Some(format!("cannot read {}: {e}", path.display())),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_the_defaults() {
        let c = Config::parse("").unwrap();
        assert_eq!(c, Config::default());
        assert_eq!(c.popups.timeout_normal, 10);
        assert_eq!(c.history.keep_days, 30);
    }

    #[test]
    fn the_example_parses() {
        let text = include_str!("../../../packaging/examples/config.toml");
        assert_eq!(Config::parse(text).unwrap(), Config::default());
    }

    #[test]
    fn unknown_keys_are_errors() {
        assert!(Config::parse("[popups]\ntimeout = 3").is_err());
        let c = Config::parse("[popups]\ntimeout_low = 3\nmax = 2").unwrap();
        assert_eq!(c.popups.timeout_low, 3);
        assert_eq!(c.popups.max, 2);
    }
}
