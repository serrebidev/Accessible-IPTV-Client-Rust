//! Link fix for the `wx` `MediaCtrl` Linux backend.
//!
//! wxdragon-sys 0.9.24 probes `gstreamer-video-1.0` for its Linux media
//! support, but when the build machine has `gstreamer-player-1.0`, the
//! wxWidgets GTK media backend calls the `GstPlayer` API (`gst_player_*`)
//! and the app links it directly. Release builds leave that module out, so
//! wx uses its plain `GStreamer` backend and the package does not need
//! libgstplayer, which most Fedora installs lack.
// A build script opens no console window: hidden_command's reason does not apply.
#[allow(clippy::disallowed_methods)]
fn main() {
    // Compile the gettext catalogs in `po/` to the `locale/` tree
    // `patois::embed_domain!` reads at compile time. Without the
    // gettext tools on PATH the build still succeeds, with a Cargo
    // warning and no translations (patois-build's contract).
    patois_build::compile_translations("po", "locale");
    // The updater's minisign public key: line 2 of the committed
    // public key file (the secret half lives only in the release
    // pipeline's MINISIGN_KEY secret and the owner's vault).
    let pub_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/minisign.pub");
    println!("cargo:rerun-if-changed={}", pub_path.display());
    let text = std::fs::read_to_string(&pub_path).expect("assets/minisign.pub is committed");
    let key = text
        .lines()
        .nth(1)
        .expect("minisign.pub holds the key on line 2")
        .trim();
    println!("cargo:rustc-env=IPTV_MINISIGN_PUBLIC_KEY={key}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
        && std::process::Command::new("pkg-config")
            .args(["--exists", "gstreamer-player-1.0"])
            .status()
            .is_ok_and(|s| s.success())
    {
        println!("cargo:rustc-link-lib=gstplayer-1.0");
    }
}
