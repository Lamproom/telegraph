//! `telegraph-board`: Telegraph's popups and its drawer. One GTK process
//! draws both, from the daemon's snapshots: the popups in a layer-shell
//! window at the top right, the drawer from the bar like every Lamproom
//! drawer.

#![cfg_attr(not(target_os = "linux"), allow(unused))]

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("telegraph-board is the Linux (Wayland layer-shell) popups and drawer");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
mod card;
#[cfg(target_os = "linux")]
mod drawer;
#[cfg(target_os = "linux")]
mod focus;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod popups;
#[cfg(target_os = "linux")]
mod thread;

#[cfg(target_os = "linux")]
fn main() -> gtk::glib::ExitCode {
    linux::main()
}
