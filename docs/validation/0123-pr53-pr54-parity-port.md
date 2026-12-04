# 0123 — Python PR #53 + #54 parity port

Python PR #53 (htibcsike), merged as 1ea5d77f and shipped as
Python v1.152.11, and PR #54, merged as 0bc90836 and shipped
as Python v1.152.12 ("Protect recordings during shutdown and
verify archive download output"). Ported under Brandon's
cross-version parity rule; ships as Rust v0.4.51.

## Audit verdicts

Each Python fix was audited against the Rust tree before
porting. Already-correct and not-applicable items are
recorded here with their reasons, so the next audit does not
re-open them.

### PR #53

1. **Storage-probe freshness (storage_monitor.py)** — GAP.
   Rust used the same launch-deadline rule (`now <= deadline
   + POLL_SECONDS`). Ported: `SpaceMonitor` stamps each
   measurement's completion in `measured_at`; freshness is
   `now - completed <= 2 * POLL_SECONDS` via
   `measurement_is_fresh`. Test
   `slow_probe_measurement_is_fresh_when_it_finishes` is a
   pure-function rule test — a real-time discriminating test
   would need a probe slower than 10 s.
2. **Seek verification (media_navigation.py)** — GAP. Rust
   `PendingSeek::outcome` used a flat `|position - target|
   <= 1000`. Ported: tolerance is now `min(1000, |target -
   origin| / 2)` and the position must be `>= 0`. Test
   `short_seek_waits_for_the_clock_to_move_toward_the_target`
   mirrors the Python cases.
3. **Hungarian Windows-1250 subtitles (subtitle_cues.py)** —
   GAP, worse than Python: Rust `decode_bytes` honored BOMs
   then fell back to `from_utf8_lossy`, with no encoding
   detection at all. Ported as an approximation: valid UTF-8
   short-circuits; otherwise a Hungarian UI plus a
   double-acute byte (0xD5/0xDB/0xF5/0xFB) decodes as
   windows-1250. The 128-entry `CP1250_HIGH` table was
   verified byte-for-byte against Python's cp1250 codec
   (undefined slots → U+FFFD on both sides). Limitation,
   documented: Rust has no encoding detector, so the French
   cp1252 and Russian cp1251 Python tests have no Rust
   equivalent — a Western file carrying a lone double-acute
   byte under a Hungarian UI will mis-decode those bytes.
   The general cp1252 fallback gap is pre-existing and out
   of scope for this port. `load_cues` now takes the UI
   language; `prompt_subtitle_file` passes the configured
   language into the loader thread.
4. **Staged-restore byte limit (full_backup.py)** — ALREADY
   CORRECT in effect. Rust's `stage_restore` pre-check
   measures `serde_json::to_vec(&checked).len()`, which is
   exactly the UTF-8 bytes that would be written (no ASCII
   escaping), and the journal is only replaced after the
   check passes. No code change. Tests added anyway:
   `stage_restore_measures_unicode_backup_in_utf8_bytes`
   (8.3M two-byte letters, ~16.6 MB UTF-8 but ~50 MB
   escaped, stages fine) and
   `oversized_staged_restore_preserves_the_pending_journal`
   (8.5M letters refused, journal byte-identical).
5. **Omitted Xtream expiry (account_info.py)** — GAP. Rust
   `expiry_lines(None)` returned "Expires: Never (no expiry
   date set)" and the report called it unconditionally.
   Ported: the report checks `user.get("exp_date").is_some()`
   — present (null/empty/zero included) → expiry lines,
   absent → "Expires: Not reported by the server". Test
   `omitted_xtream_expiry_is_not_reported`.

### PR #54

A. **Shutdown protection (main.py, recorder.py)** — PARTIAL
   GAP. Rust `RecordingEngine::active_count()` already
   counts the `active` map length, which includes
   exited-but-uncollected finishes (safer than Python's
   `list_active`), and spawn inserts into `active`
   immediately, so there is no "starting accounts" hole.
   Test `exited_process_still_counts_until_its_finish_is_collected`
   pins that. Ported: the tick gate counts catch-up
   preparation as pending (`catchup_preparation_pending` —
   staged downloads or a pending Download resolve, the
   same expression `import_blocker` already used) via
   `shutdown_ready_after_recordings`, and both fire sites
   (the 60 s countdown expiry and the "Shut Down Now"
   button) re-check readiness before disarming and shutting
   down; when not ready they hide the dialog and clear
   `shutdown_attempted`, re-arming for the tick. Not
   ported: destroying the countdown dialog the moment a
   recording starts mid-countdown — the tick holds no dialog
   reference; the dialog self-cancels at fire time instead.
B. **Archive-download output verification (main.py)** — GAP.
   Rust `finish_staged_download` fell to the final else on
   success without production: file removed, row "Failed:
   nothing was recorded", no error box. Ported: an
   `unusable_output` branch (success, not stopped by user,
   no production) before the final else shows "No usable
   download file was created.\n{path}" and sets the row
   Failed, no retry. `output_has_media` strengthened with
   `is_file` (a directory at the output path is not media);
   its only caller is the staged-download finish. Test
   `output_has_media_cases` covers the directory case.
   `finalize_timed_out` is N/A — Rust has no separate
   finalize step. Return-to-catch-up navigation is N/A —
   Rust has no such helper; the downloads window is the
   surface and the error box is the port.
C. **Schedule-next-occurrence guard (dvr.py)** — ALREADY
   CORRECT. Rust `schedule_next_occurrence` logs "Invalid
   recurring recording {id}: {error}" on Err and returns,
   after `mark_finished_inner` + `save_logged`. No change.
D. **Backup numeric ids + successor restore (full_backup.py)**
   — GAP in two places. `validate_bundle` required a string
   id (`Value::as_str`); `restored_jobs` used `?` on the
   successor computation, so one unrepresentable successor
   failed the WHOLE restore. Ported: numeric ids normalize
   to their string form before checks (dedupe then catches
   42/"42" mixes), and successor failures warn-and-continue.
   Tests `numeric_recording_id_round_trips_as_its_string`
   and `mixed_numeric_and_string_ids_for_one_recording_are_rejected`.
   Note: `DvrJobCheck::valid()` requires non-empty weekdays
   for repeat "weekdays" and `valid_time` caps times at
   253402300799, so the successor-failure guard is
   unreachable from any valid bundle (same as the
   schedule-next-occurrence arm); Python's own test for it
   injects the failure. No dedicated Rust test for the
   guard was written, deliberately; a code comment records
   this where the test would go. `DvrScheduler::load`
   already normalizes numeric ids and `valid_stored_job`
   already accepts them, matching Python.
E. **Catch-up window days (catchup_urls.py, client_epg.py)**
   — GAP. Rust `within_catchup_window` used `parse_days`
   (f64 parse, saturating `as i64` cast; "inf" → i64::MAX)
   with no clamp: negative days inverted the window,
   huge/inf values overflowed `days * 86_400`. Ported:
   `archive_window_days` (rejects non-finite and
   out-of-i64-range floats) and a clamp to
   `MAX_ARCHIVE_DAYS = 999_999_999` (timedelta.max.days).
   Test `archive_window_handles_unusable_numbers` mirrors
   Python's parametrize.
F. **DST fold planning (planning_tools.py)** — GAP. Rust
   `next_weekday_job_from` computed the end from the wall
   time with `end_fold`, so a fold-crossing programme would
   compute stop <= start on later non-fold weeks and never
   schedule again. Ported: when the window crosses a fold
   (wall end <= wall start with positive duration) the end
   is programme start + elapsed duration. Test
   `autumn_fold_recording_persists` (Budapest 2026-10-25
   02:50 fold 0 → 02:10 fold 1, 20 elapsed minutes;
   successor Nov 1: start 01:45Z, stop 02:17Z).
G. **Recording-library restore hardening
   (recording_library.py)** — GAP. Rust wrote the index
   BEFORE acquiring the destination, had no stamp checks,
   and on trash-removal failure removed the destination
   without rolling the index back. Ported as a full rewrite
   of `restore()` to Python #54's order: acquire the
   destination exclusively first (hard link, else exclusive
   copy), verify stamps (samestat) after acquire, after the
   index write, and before removing the trash copy; the
   index entry uses the restored file's own size/mtime;
   failure rolls the index back and discards the copy; a
   copy failure leaves no partial media. Tests
   `late_restore_collision_preserves_the_other_recordings_index`
   and the extended `trash_restore_and_delete_round_trip`.
   Two compile fixes during the port: the `OCCUPIED` const
   was added after the rewrite referenced it, and two
   let-chains were rewritten as nested ifs (edition 2021).
   One test-editing accident: inserting the new storage
   monitor test between `#[cfg(windows)]` and `#[test]`
   stripped the Windows gate from
   `different_drives_warn_separately`, which then failed
   on Linux (Windows paths do not split there); the gate
   was restored.
H. **Recording titles (recording_library.py)** — GAP for
   scan only. Rust `clean_info` used `safe_title` for both
   title and channel; `safe_title` rejects "://" / "www."
   and truncates over-240-char titles, while Python's
   `_local_title` keeps URL-like titles and rejects
   over-240 outright. Ported: `local_title` (strip; "" if
   over 240 chars or any control char) used for "title" in
   `clean_info`; channel stays `safe_title`. Tests
   `local_title_rules_match_python` and
   `scan_keeps_a_url_like_title`. `rename_title` already
   validated exactly like `_local_title`. No change there.
I. **Reminder-limit localization (programme_reminders.py)**
   — N/A. Rust has no `ReminderStore.add` with a limit
   error (the store truncates to `MAX_REMINDERS = 500`);
   no equivalent string exists. No code.
J. **Updater release-notes summary (updater.py)** — N/A.
   Rust has no `summarize_release_notes` helper
   (release-notes localization exists in i18n.rs but no
   truncating summarizer). No code.

## i18n

One new user-visible string: "No usable download file was
created.\n{path}". Added to all 13 catalogues, translations
harvested from the Python catalogues at the #54 merge commit
(0bc90836) — placeholder sets match ({path}). All other
changes are log messages, which Rust core does not
translate. `msgfmt --check` clean on all 13 catalogues (Mac
gate; msgfmt is not installed on this VM).

## Windows build failure after the v0.4.51 tag (2026-12-04)

The v0.4.51 release run failed its Windows leg: `file_identity`'s Windows arm used
`MetadataExt::volume_serial_number()` / `file_index()`, which are still unstable
(`windows_by_handle`, rust-lang/rust#63010) and return `Option<u32>` / `Option<u64>`.
The Mac gate never saw it — the arm is `cfg(windows)`-gated out on macOS/Linux.
Fix (shipped as v0.4.52): Windows uses the size+mtime identity, like any platform
without a device/inode pair. Verified before re-release with
`cargo check -p iptv-core --target x86_64-pc-windows-gnu` and the matching clippy
run on this VM (the windows-gnu std is installed in the toolchain).

Lesson: a port that adds `cfg(windows)` code must be checked against the Windows
target here (`cargo check -p iptv-core --target x86_64-pc-windows-gnu`) before the
release run — the Mac gate does not cover Windows-only arms.

## Gate

Run on Brandon's MacBook Air (heavy-compute routing), tree
10ceb3a: `cargo fmt --all -- --check` clean; `cargo clippy
--locked --workspace --all-targets -- -D warnings` clean
(after fixing 7 findings from the first gate run: an
i64-to-f64 precision-loss cast, a too-long
`check_background`, a complex test-case type, unchecked
`Instant` subtractions in the freshness test, and doc
backticks); `cargo test --locked --workspace` 589 passed /
0 failed (544 in iptv-core lib, incl. the 13 new tests);
playlist parity PASS against the a29ad9a3 checkout;
`msgfmt --check` clean on all 13 catalogues; `git diff
--check` clean. The VM's libclang was missing (VM
replacement wiped apt packages) and the dpkg lock was held
by the platform replay, so the app-crate check ran only on
the Mac. The Mac's `~/pyparity` clone had vanished since
the #52 gate; it was re-cloned at the pin before the parity
run.
