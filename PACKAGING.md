# Packaging the Rust client

Status: live. Brandon approved the workflow on 2026-11-01;
`.github/workflows/release.yml` implements this layout: per-OS
gates (fmt, Clippy, tests), a package per platform, and a publish
job that writes `update-manifest.json` and creates the release for
a `v*` tag.

## Local build

```
cargo build --release -p iptv-app
```

The binary is `target/release/iptv-app` (`iptv-app.exe` on Windows).
It runs with no beside-files: the English User Guide is compiled in,
and configuration is created on first save in the user's config
directory.

## Release layout (what the workflow produces)

One archive per platform, mirroring where the app looks for its
data files at runtime:

- the `iptv-app` binary;
- the bundled libVLC runtime beside the binary (the platform
  `libvlc` library, its core library, and a `plugins/` folder):
  the built-in player loads the bundled copy first, so playback
  works with no VLC install; a system VLC is only a fallback.
  Added 2026-11-02 after the v0.3.2 package shipped without it
  and the built-in player could not start (validation 0048);
- the bundled FFmpeg executable beside the binary (issue
  #216): recording, archive downloads, catch-up captures, clips
  and subtitle extraction resolve it through the iptv-core
  ffmpeg resolver (beside the executable, then a `tools/`
  subfolder beside it, then PATH), so they work on a clean
  install with no system FFmpeg. Windows and macOS ship the
  pinned eugeneware/ffmpeg-static b6.1.1 single-file builds
  (SHA-256 pinned in the release workflow); Linux ships the
  Debian ffmpeg with its rpath pointed at the bundled `lib/`.
  The workflow executes each packaged copy with a scrubbed PATH
  before upload;
- `docs/help/*.md` — the English guide plus the 13 translated
  guides ported from the Python client (validation 0091), in the
  same one-file-per-language layout the guide loader probes.
  Executable-relative discovery also has a gap when the working
  directory differs (audit S08);
- Translations are embedded in the binary (patois, since
  v0.4.23): the catalogues in `crates/iptv-app/po/<lang>.po` —
  the Python client's `iptvclient` and `release_notes` domains
  merged per language by `tools/merge_catalogues.py` — are
  compiled by the build script and embedded, so no locale
  folder ships beside the executable. Untranslated strings
  fall back to English at runtime, as they do in Python. See
  the
  [feature parity audit](docs/feature-parity-audit.md#previously-documented-limits-still-relevant);
- `update-manifest.json` — the updater manifest asset, uploaded as
  a separate release asset next to the archive, with fields:
  `version`, `asset_filename`, `download_url`, `sha256` (of the
  archive), and an optional `installer` object
  (`asset`/`asset_name`/`asset_filename`, `download_url`, `sha256`).

## Update check contract

Since v0.4.0, updates run on ship-shape (the same signed
updater as BlindRadio). Help → Check for Updates — and the
optional launch check in Options — ask Forgejo for the latest
release; when its version is newer, ship-shape requires the
platform asset below AND its `.minisig` sibling, downloads
both, and verifies the minisign signature against the public
key compiled into the app (assets/minisign.pub; the secret
half signs in the release workflow from the MINISIGN_KEY
Actions secret and lives in the owner's vault, never in
git). A release without signature pairs offers no update.

Asset names are fixed by ship-shape's contract and the
archive contents sit at the root (the updater extracts over
the app folder):

- `accessible-iptv-client.zip` — Windows (portable);
- `accessible-iptv-client.tar.gz` — Linux (portable), built in a
  Debian 13 container: glibc 2.41 or newer, so Debian 13 and
  Fedora 45 and later. libVLC's plugins carry their own ffmpeg
  and codec libraries in `lib/` (`tools/linux/bundle-deps.sh`);
  GTK, GStreamer, graphics, audio and GnuTLS come from the host.
  The release's Linux smoke job checks every ELF file resolves and
  the app starts in Debian 13 and Fedora 45 containers;
- `accessible-iptv-client.dmg` — macOS. The macOS package is
  a bare unsigned binary rather than a signed app bundle, so
  ship-shape falls back to opening the verified disk image
  for a manual install there; Windows and Linux self-install
  and relaunch.

Transition: `update-manifest.json` is still published,
pointing at `accessible-iptv-client.zip`, so installs up to
v0.3.2 (the hand-rolled updater) can download the new
package and move onto the signed updater.
