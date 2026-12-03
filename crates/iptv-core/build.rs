//! Link fix for the `wx` `MediaCtrl` Linux backend, same as the
//! app crate's build script: wxdragon-sys probes
//! `gstreamer-video-1.0`, but when the build machine has
//! `gstreamer-player-1.0` the wxWidgets GTK media backend calls
//! the `GstPlayer` API in it. Release builds leave that module
//! out, so wx uses its plain `GStreamer` backend instead.
//!
//! This crate needs the directive too: in a workspace build,
//! Cargo unifies the app crate's `patois/wx` feature into this
//! crate's patois dependency, so this crate's test binaries link
//! wxdragon-sys without the app crate's build script applying.

// A build script opens no console window: hidden_command's reason does not apply.
#[allow(clippy::disallowed_methods)]
fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
        && std::process::Command::new("pkg-config")
            .args(["--exists", "gstreamer-player-1.0"])
            .status()
            .is_ok_and(|s| s.success())
    {
        println!("cargo:rustc-link-lib=gstplayer-1.0");
    }
}
