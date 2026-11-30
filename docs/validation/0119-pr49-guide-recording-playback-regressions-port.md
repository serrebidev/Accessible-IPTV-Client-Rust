# 0119 — Python PR #49 port (remaining guide, recording, playback regressions)

Spec: Python PR #49 by htibcsike, "Fix remaining guide, recording, and
playback regressions" (squash merge 3102a006, base 9305ff93), shipped as
Python v1.152.7. Per Brandon's parity rule (2026-11-27), each fix was
audited against the Rust client first; only the missing behaviour was
ported. Data compatibility both ways is unchanged: no persisted shape
changed — every new state below is session-only, like Python's.

## Ported

- Gzipped guide resume validation (core `epg.rs`): a resumed download
  now requires HTTP 206 and a `Content-Range` whose start is exactly
  the saved offset, with a sane end/total, validated before the local
  file is opened for append; a mismatch discards the partial. A
  response that writes past its declared end is discarded the same
  way. Verification streams the assembled file to EOF whenever the
  download was resumed or no total was declared — equal byte counts
  can splice two incompatible copies — and a failed verification now
  deletes the assembled file so the next attempt starts clean, instead
  of keeping it for a doomed resume.
- Automatic-import interval (core `epg.rs`): the hours-to-seconds
  conversion is sanitized — NaN, infinite or overflowing values fall
  back to the six-hour default, negatives clamp to zero — and the
  elapsed check treats a missing or far-future stamp as elapsed,
  matching Python's `_get_epg_auto_interval_seconds` and
  `_epg_import_interval_elapsed`. `should_auto_import_epg` uses both.
- Freshness-check failure: a read error on the automatic-import check
  (a transient store lock) no longer counts as "guide unusable" —
  the round is skipped and logged, instead of importing on a guess.
- Minute-timer due check: the 60-second guide timer now checks the
  automatic deadline even while the window sits in the tray
  (`refresh_epg_when_due`): due when the PR #48 incomplete-attempt
  retry time for the current sources has come, or the sanitized
  interval has elapsed since the last complete import. A zero
  interval does not arm the timer (it still forces an import at
  playlist load, as before). Dispatching only enqueues the usual
  flow; the freshness decision itself stays on the read worker.
- Media probe ownership: every probe attempt owns a distinct id.
  Registration holds the in-flight lock across the process/URL
  inserts, so a registration cannot land after retirement drained
  the maps; a superseded probe's cleanup and cache store run only
  while it still owns its slot. No new probe starts while the app
  is closing. Rust keeps the PR #48 asynchronous retirement (no
  barrier wait on the UI thread).
- Stopped-player connection accounting: the queued VLC stop now
  carries a completion flag the ops worker sets after the engine
  stops. Until it is set, the stopped player still counts in
  `account_connections_in_use` (via its retained channel) and in
  `single_stream_busy` (via the last played URL), so its provider
  connection is released only when playback really finished.
- Continue Watching checkpoint: the periodic/stop checkpoint writes
  under the session's resume key, which the Continue Watching save
  already retired when the user deleted the playing item's saved
  position. Previously the checkpoint derived the key from the
  channel and silently recreated the deleted entry; now an empty
  key stops tracking for that play, and tracking resumes at the
  next play.
- Recordings folder: Open Recordings Folder creates and opens the
  folder on a detached thread, so an offline network share cannot
  freeze the window; a persisted `recordings_dir` value containing
  a NUL byte counts as unset, with the rest of the configuration
  retained.
- Context-menu row targeting: Scheduled Recordings' list gained a
  right-click binding (`context_row_select`, keep-multi): a click
  inside the current selection leaves the group alone, a click
  outside collapses the selection to the clicked row and focuses
  it. The menu still arrives through the context-menu event, so it
  opens exactly once on every platform; on wxGTK the native event
  alone never selected the row (Python's `dialog_utils` fix).

## Already correct in Rust

- Non-XMLTV roots are rejected before any channel data imports
  (audit E05); a refused source simply does not count as loaded.
- Explicit `.gz` guide URLs already route straight to the resumable
  downloader in a single request, and the response is dropped
  (closed) before any retry.
- The freshness check already runs on the guide read worker, and
  the store is WAL with a 20-second busy timeout, which absorbs
  the transient SQLite locks Python retries around.
- Reconnect-budget expiry (both the startup and the quiet budget)
  already funnels to the same session stop, which ends the session
  and queues the VLC stop; a stopped channel reports not-showing
  because the session is cleared at stop.
- Recording Library metadata: durations are validated (finite,
  non-negative) before a row is built, and an unreadable or
  over-nested metadata index takes the corrupt path — a warning,
  with the folder's media still listed.
- Continue Watching's writer already marks the player's history
  write pending and retires a removed live resume key on success;
  only the checkpoint's use of that key was missing (ported above).
- The Set Recordings Folder dialog already opens unseeded, so the
  OS chooses the initial location when the previous folder is an
  offline share.

## No Rust counterpart

- Python's usable-until guide cache and WAL fingerprint: the
  freshness decision runs on the read worker against the store
  itself, so there is no GUI-thread scan to cache away.
- Transport-control focus rescue: the Rust player window has no
  Play/Pause/Stop buttons to disable (media surface, sliders,
  labels, track chooser, one fullscreen button), and it never
  disables a focused transport control.
- Config save lock re-entrancy: Rust's `Persist` is a UI-thread
  handle with no re-entrant lock; the Continue Watching history
  uses its writer-thread + apply-on-completion pattern.
- Python's ChannelEPGDialog programme list: Rust's per-channel
  guide is the main-window list (no context menu exists on that
  surface), and the catch-up programmes window is a single-
  selection ListBox, which has no item right-click event in
  wxdragon. The multi-selection ListCtrl surface Python's fix
  protects — Scheduled Recordings — received it.
- PR #49's Hungarian release-notes catalogue entry: release notes
  localisation is a Python-only mechanism, as in the PR #45/#47
  ports. PR #49 adds no new interface strings.

## Gate

Local gate on this branch (2026-11-30): `cargo fmt --all -- --check`
clean; `cargo clippy --locked --workspace --all-targets -- -D warnings`
clean (fallout fixed in the port's own code: a `float_cmp` allow on the
interval test's exact constants, `clone_from` for the last-played URL,
an if-let restructure in the due check); `cargo test --locked
--workspace` 567 passed / 0 failed (iptv-core 522, iptv-app 25,
iptv-vlc 9, remaining suites 11); playlist parity PASS against the
a29ad9a3 checkout; `git diff --check` clean; `msgfmt --check` clean on
all 13 catalogues (no new strings in this port).
