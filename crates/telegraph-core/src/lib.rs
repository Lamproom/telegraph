//! Everything Telegraph knows that is not D-Bus or drawing: where files
//! live, the config, the notification model, the popup lifecycle (`desk`),
//! body markup, the history store, the socket protocol and the bar line.

pub mod bar;
pub mod config;
pub mod desk;
pub mod image;
pub mod markup;
pub mod model;
pub mod paths;
pub mod protocol;
pub mod share;
pub mod store;
pub mod thread;
pub mod time;
pub mod transport;
pub mod waybar;

pub use bar_anchor::{Anchor, Edge};

/// This build: the version, and the commit it was built from when known.
pub fn version() -> String {
    match env!("TELEGRAPH_COMMIT") {
        "" => env!("CARGO_PKG_VERSION").into(),
        commit => format!("{} ({commit})", env!("CARGO_PKG_VERSION")),
    }
}

/// Unix time in milliseconds.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}
