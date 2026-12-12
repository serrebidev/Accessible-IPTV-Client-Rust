# Worker report — five fixes (#121–#125)

Base: `3305afe` (v0.4.63, branch `main`). Five commits, one per fix, in order.
Not pushed, not tagged, version not bumped. `WHATS_NEW_TEXT`, `CHANGELOG.md`,
and both workflow directories untouched.

## Commits

1. `41d5c87` — Fix native OS trust roots being ignored by all HTTP agents
2. `f66be7f` — Fix macOS config living in the app bundle and ~/.config
3. `74e7015` — Fix macOS Dock click doing nothing while the window is hidden in the tray
4. `146cc67` — Fix MPV being unfindable on macOS
5. `db75c28` — Fix category tree being unreadable by VoiceOver on macOS

## Final gates (run on the final tree)

- `cargo test --locked --workspace`: **686 passed, 0 failed, 5 ignored**
  (iptv-app 30, iptv-core unit 636, integration 4+1+3+3+9, rest 0; ignored are
  the release-only scale benches). Overall exit 0.
- `cargo clippy --locked --workspace --all-targets -- -D warnings`: **clean**
  (exit 0, no warnings). The first clippy run found 4 issues in the new code
  (a redundant closure in `http.rs`, a cloned-ref-to-slice in a config test,
  and `too_many_lines` on `main()` and `play_channel_inner()` after the new
  wiring). Those were fixed and folded into their own fix commits with fixup
  commits + autosquash rebase before any push, which is why the hashes above
  differ from the first-pass hashes.
- `cargo fmt --all --check`: **clean** (exit 0).
- `cargo check -p iptv-app` on this Linux box: **passes** (first run 5m 53s
  building wxWidgets; later runs a few seconds). wx native deps are present.

## Fix 1 (#121 native OS trust) — `41d5c87`

Files changed: `Cargo.toml`, `Cargo.lock`, `crates/iptv-core/Cargo.toml`,
`crates/iptv-core/src/http.rs` (new), `crates/iptv-core/src/lib.rs`,
`crates/iptv-core/src/sources.rs`, `crates/iptv-core/src/cast.rs`,
`crates/iptv-core/src/catchup_direct.rs`, `crates/iptv-app/src/buffer.rs`.

- New `iptv_core::http::http_agent_builder()` returning
  `ureq::config::ConfigBuilder<ureq::typestate::AgentScope>`. All four bare
  `ureq::Agent::config_builder()` sites now start from it and keep their
  existing options (sources 5 min global timeout; cast probe 3 s;
  catchup_direct `max_redirects(0)`, `http_status_as_error(false)`, timeout
  param; buffer.rs 5 s).
- Workspace deps added: `rustls-native-certs = "0.8"` (0.8.5; for rustls
  0.23.46, the version ureq 3.5.2 uses per Cargo.lock), `webpki-root-certs =
  "1"` (1.0.12, same Mozilla set ureq ships, in DER form), and
  `rustls = { version = "0.23", default-features = false, features =
  ["logging", "ring", "std", "tls12"] }` mirroring ureq's own rustls features.
- Deviation from the brief, forced by the ureq 3.5.2 API: ureq does **not**
  accept an arbitrary rustls `ClientConfig` (verified in the registry source,
  `tls/rustls.rs`). Its merge point is `TlsConfig` with
  `RootCerts::Specific`, from which ureq builds a `RootCertStore` via
  `add_parsable_certificates`. So the merged set is passed that way:
  webpki roots plus `rustls_native_certs::load_native_certs()` certs,
  deduplicated, each filtered through a real parsable check against
  `rustls::RootCertStore` (unparsable native certs are skipped one by one,
  the load never fails), cached in a `OnceLock`. Exposed for tests:
  `merged_root_store()`, `merged_root_count()`, `webpki_root_store()`.
  Verification stays fully on: no `disable_verification`, no custom verifier,
  hostname verification untouched.
- Tests added (`http.rs`): `shared_builder_builds_an_agent` (builds an agent;
  config reports verification enabled), `merged_root_store_is_non_empty`,
  `merged_roots_still_contain_webpki_roots` (merged count >= webpki-only
  count). No network.
- Core tests after this fix: 629 unit passed, 0 failed (plus integration
  suites passing).

## Fix 2 (#122 macOS config location) — `f66be7f`

Files changed: `crates/iptv-core/src/config.rs`, `crates/iptv-app/src/main.rs`.

- Pure helpers take explicit inputs so the macOS decisions are testable on
  Linux: `user_config_dir_for(is_macos, is_windows, home, xdg, appdata)`,
  `default_write_target_for(is_macos, user_target, exe_target, exe_writable,
  cwd_writable)`, `config_candidates_for(is_macos, exe_file, cwd_file,
  user_file, legacy_file)`. Real functions pass `cfg!(target_os = "macos")`.
- macOS `user_config_dir()` returns
  `~/Library/Application Support/AccessibleIPTVClient` (XDG ignored);
  Windows/Linux unchanged. macOS `default_write_target()` always returns the
  per-user file, never the exe dir (inside the `.app` bundle) or cwd.
  macOS `config_candidates()` order is [new user file, exe dir file, cwd
  file, legacy `~/.config`-style file]; other platforms keep the existing
  order and consecutive-only dedup.
- `pub fn migrate_config_to_user_dir() -> Option<PathBuf>`: macOS-only real
  work, `None` elsewhere. Copies the first existing legacy file (exe dir,
  cwd, legacy `~/.config` path) to the new per-user file with
  `create_new` (never overwrites), creates the directory, never touches the
  legacy file. Called in `bind_browser` before `config::load`, gated with
  `#[cfg(target_os = "macos")]` at the call site.
- Tests added (6): macOS user dir shape (incl. legacy XDG variants), macOS
  write target ignoring a writable exe dir (and non-mac sanity), macOS
  candidate ordering (and non-mac order unchanged), migration copies the
  first legacy file with legacy byte-identical afterwards, migration never
  overwrites an existing new file, migration is a no-op off macOS. Hand-rolled
  unique temp dirs under `std::env::temp_dir()` (tempfile is only a transitive
  lock entry, so no new dev-dependency).
- Core tests after this fix: 635 unit passed, 0 failed.

## Fix 3 (#123 Dock reopen) — `74e7015`

Files changed: `crates/iptv-app/src/main.rs`.

- The `wxdragon::main` closure in `main()` now names its App argument and,
  under `#[cfg(target_os = "macos")]`, registers `on_reopen_app` (AppEvents
  trait, already in scope via `wxdragon::prelude::*`) capturing an
  `Arc<Mutex<Option<Frame>>>` slot filled in right after the frame is built.
  The callback no-ops while the slot is empty (Frame's fields are a `u64`
  handle and a raw pointer, so `Frame` is `Send` automatically — no unsafe
  wrapper needed, which matters because macOS builds forbid unsafe code).
  Body: `if !frame.is_shown() { frame.show(true); } frame.raise();`
  `#[allow(clippy::too_many_lines)]` added to `main()` (existing style).
- Tests added: `macos_dock_reopen_is_registered` (source-level, same style as
  `category_tree_keeps_native_item_accessibility`): asserts the macOS gate,
  `is_shown()`, `show(true)`, `raise()` around the registration. Passes.
- Live-region announcements untouched.

## Fix 4 (#124 macOS MPV candidates) — `146cc67`

Files changed: `crates/iptv-core/src/playback.rs`, `crates/iptv-app/src/main.rs`.

- `macos_candidates("MPV")` now returns `["mpv", "/opt/homebrew/bin/mpv",
  "/usr/local/bin/mpv", "/Applications/mpv.app/Contents/MacOS/mpv"]`.
  The existing test that asserted MPV was empty on macOS is inverted to
  assert all four are present.
- New `pub fn resolve_mpv_executable(custom_path: &str, home: &Path,
  path_lookup: &dyn Fn(&str) -> Option<PathBuf>) -> Option<PathBuf>` with the
  specified order: (1) non-empty custom path returned exactly as configured,
  no fallback (mirrors the existing Custom semantics in `main.rs`: the path
  is used as-is and a spawn failure is reported); (2) PATH lookup hit;
  (3) `/opt/homebrew/bin/mpv`; (4) `/usr/local/bin/mpv`;
  (5) `/Applications/mpv.app/Contents/MacOS/mpv`;
  (6) `~/Applications/mpv.app/Contents/MacOS/mpv` (injected home).
  Steps 3–6 return the first that exists. The existence probe is injected
  into a private `resolve_mpv_with_probe` so tests never touch real system
  paths. Also adds `pub fn path_lookup(name)` (real PATH search) for callers.
- Wiring: both the Named launch and the Custom launch in `main.rs` resolve
  MPV on macOS through this function (Custom passes the configured path, so
  it stays authoritative; Named passes `""`). **The MPV IPC subtitle session
  already flows through the same launch**: `launch_external` spawns
  `external_argv(name, exe, …)` and attaches `MpvIpcSession` for MPV
  launches, receiving the same resolved `exe` — so no separate IPC-side
  change was needed beyond resolving before that shared launch.
- Tests added: `macos_mpv_resolution_order` covering custom-authoritative
  (even when missing and PATH would answer), PATH wins over all on-disk
  locations, Homebrew before `/usr/local`, `/usr/local` alone, system bundle
  before home bundle, home bundle from the injected (temp-dir) home, and
  `None` when nothing exists; candidate-table test updated as above.
- Core tests after this fix: 636 unit passed, 0 failed. `cargo check -p
  iptv-app` passes with the new wiring (the `cfg!` branches are type-checked
  on Linux).

## Fix 5 (#125 category tree VoiceOver on macOS) — `db75c28`

Files changed: `crates/iptv-app/src/a11y_tree.rs`, `crates/iptv-app/src/main.rs`.

- `mod a11y_tree`, its `use`, the crate-level unsafe gate
  (`cfg_attr(not(any(linux, macos)), forbid(unsafe_code))`), and the
  selection binding in `bind_browser` are now
  `#[cfg(any(target_os = "linux", target_os = "macos"))]` (with the negated
  native-tree binding gated `not(any(...))`). Windows keeps native
  wxTreeCtrl. No accessible-name override added on the tree;
  `category.set_name("Categories")` unchanged.
- Inside `a11y_tree.rs`, every GTK-specific item is now
  `#[cfg(target_os = "linux")]`: the `#[link(name = "gtk-3")]` extern block,
  the GDK key constants, `view()` (`gtk_bin_get_child`), the
  `gtk_tree_view_set_enable_search` call in the builder, and the
  `gtk_bindings_activate` body of `go_to()`. On macOS `go_to()` is a plain
  `ctrl.select(...)` + `report_selection(...)`, identical in types to the
  Linux fallback path. No new unsafe code.
- Tests: existing `category_tree_keeps_native_item_accessibility` still
  passes, and new `category_tree_shim_is_enabled_on_macos` asserts the
  `any(linux, macos)` gate on both the module and the import. Ran together:
  2 passed. `cargo check -p iptv-app` passes on Linux.

## Not verified

- **macOS compilation**: this box is Linux. All macOS-only code (Fix 3
  registration, Fix 5 shim without GTK) is `#[cfg]`-excluded here, so it was
  verified only against the wxdragon 0.9.25 registry sources (AppEvents
  trait signature `Fn() + Send + 'static`, `Frame::show/is_shown/raise`,
  DataView API cross-platform) and by keeping the macOS code minimal and
  type-identical to the Linux path. The macOS-only branches that use
  runtime `cfg!` (Fix 2 helpers' callers, Fix 4 wiring) *are* type-checked
  on Linux and pass.
- No network was used in any test. Fix 1's merged roots are exercised
  through a real rustls RootCertStore parse, but no live TLS handshake
  against a private-CA server was performed.
