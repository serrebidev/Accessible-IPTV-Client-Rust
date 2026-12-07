//! Finding the `FFmpeg` executable (issue #216).
//!
//! Recording, archive downloads, catch-up captures, clips and
//! subtitle extraction all shell out to `FFmpeg`. The release
//! packages ship a copy beside the app binary (PACKAGING.md), so
//! resolution checks there first: a clean install with no system
//! `FFmpeg` on PATH still records. Before this module every call
//! site spawned the bare name `ffmpeg` and silently depended on
//! whatever the user's PATH provided — Python ships the binary
//! with the app on Windows and macOS and declares the dependency
//! on Linux.

use std::path::{Path, PathBuf};

/// The `FFmpeg` file name on this platform.
#[must_use]
pub fn ffmpeg_file_name() -> &'static str {
    if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    }
}

/// The candidate paths in resolution order: beside the executable
/// first (the layout every release package ships), then the
/// `tools/` subfolder beside it, then each PATH entry. Built from
/// parts so tests can drive the ordering without touching the
/// real executable location or environment.
#[must_use]
pub fn ffmpeg_candidates(
    exe_dir: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> Vec<PathBuf> {
    let name = ffmpeg_file_name();
    let mut candidates = Vec::new();
    if let Some(dir) = exe_dir {
        candidates.push(dir.join(name));
        candidates.push(dir.join("tools").join(name));
    }
    if let Some(paths) = path_var {
        candidates.extend(std::env::split_paths(paths).map(|dir| dir.join(name)));
    }
    candidates
}

/// The first candidate the probe accepts, as the string handed to
/// the process spawner. When no candidate exists, the bare name:
/// the operating system's own PATH lookup at spawn time is the
/// last resort, exactly what the pre-bundling code relied on.
#[must_use]
pub fn ffmpeg_path_from(candidates: &[PathBuf], probe: impl Fn(&Path) -> bool) -> String {
    candidates
        .iter()
        .find(|candidate| probe(candidate))
        .map_or_else(
            || "ffmpeg".to_string(),
            |path| path.to_string_lossy().into_owned(),
        )
}

/// Resolve the `FFmpeg` executable for a real spawn: the bundled
/// copy beside the app first, PATH after that.
#[must_use]
pub fn ffmpeg_path() -> String {
    let exe_dir = crate::config::exe_dir();
    let candidates = ffmpeg_candidates(exe_dir.as_deref(), std::env::var_os("PATH").as_deref());
    ffmpeg_path_from(&candidates, std::path::Path::is_file)
}

#[cfg(test)]
mod tests {
    use super::{ffmpeg_candidates, ffmpeg_file_name, ffmpeg_path_from};
    use std::path::{Path, PathBuf};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("iptv-ffmpeg-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn candidates_put_the_bundled_copy_first() {
        let exe_dir = Path::new("/app");
        let path_var =
            std::env::join_paths([Path::new("/usr/bin"), Path::new("/bin")]).expect("join paths");
        let candidates = ffmpeg_candidates(Some(exe_dir), Some(&path_var));
        let name = ffmpeg_file_name();
        assert_eq!(
            candidates,
            vec![
                Path::new("/app").join(name),
                Path::new("/app").join("tools").join(name),
                Path::new("/usr/bin").join(name),
                Path::new("/bin").join(name),
            ]
        );
    }

    #[test]
    fn candidates_without_an_exe_dir_start_at_path() {
        let path_var = std::env::join_paths([Path::new("/usr/bin")]).expect("join paths");
        let candidates = ffmpeg_candidates(None, Some(&path_var));
        assert_eq!(
            candidates,
            vec![Path::new("/usr/bin").join(ffmpeg_file_name())]
        );
        assert!(ffmpeg_candidates(None, None).is_empty());
    }

    #[test]
    fn resolution_picks_the_first_existing_candidate() {
        let dir = temp_dir("order");
        let bundled = dir.join(ffmpeg_file_name());
        let on_path_dir = dir.join("pathbin");
        std::fs::create_dir_all(&on_path_dir).expect("path dir");
        std::fs::write(on_path_dir.join(ffmpeg_file_name()), b"path").expect("path ffmpeg");
        let path_var = std::env::join_paths([&on_path_dir]).expect("join paths");
        let candidates = ffmpeg_candidates(Some(&dir), Some(&path_var));
        // Only the PATH copy exists: it wins over the missing
        // bundled positions.
        assert_eq!(
            ffmpeg_path_from(&candidates, std::path::Path::is_file),
            on_path_dir.join(ffmpeg_file_name()).to_string_lossy()
        );
        // The bundled copy appears beside the executable: it now
        // outranks PATH.
        std::fs::write(&bundled, b"bundled").expect("bundled ffmpeg");
        assert_eq!(
            ffmpeg_path_from(&candidates, std::path::Path::is_file),
            bundled.to_string_lossy()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolution_falls_back_to_the_bare_name() {
        let candidates = ffmpeg_candidates(Some(Path::new("/no/such/dir")), None);
        assert_eq!(
            ffmpeg_path_from(&candidates, std::path::Path::is_file),
            "ffmpeg"
        );
        assert_eq!(ffmpeg_path_from(&[], |_| true), "ffmpeg");
    }
}
