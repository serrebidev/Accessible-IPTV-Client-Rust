# 0124 — Python PR #55 parity port

Python PR #55 (htibcsike), merged as 7781e100 and shipped as
Python v1.152.13 ("Fix recording, playback, playlist and
accessibility regressions"). Ported under Brandon's
cross-version parity rule; ships as Rust v0.4.54 (v0.4.53 was
tagged but never published — see the release note at the end).

## Audit verdicts

Each Python change was audited against the Rust tree before
porting. Already-correct and not-applicable items are recorded
here with their reasons, so the next audit does not re-open
them.

### A. M3U cache validation (client_m3u.py) — N/A

Python validates a JSON channel cache on read. Rust's provider
cache is the raw playlist text (cache.rs), re-parsed on every
load; malformed text fails the parse, not a field check. There
is no JSON channel cache to validate.

### B. Playlist refresh guides (main.py) — ALREADY CORRECT

All three parts hold in Rust's data flow, verified end to end:

- A failed source keeps its previous guides: `guide_urls` in
  sources.rs gains an entry only on a successful fetch, so a
  failed source has no fetched entry and
  `merge_playlist_header_guides` keeps the previous entry.
  A source read in this load still replaces its own entry,
  even with none — matching Python.
- A failed source's channels are retained from the previous
  model (B12). Python falls back to the parsed cache; the
  mechanism differs, the effect is the same.
- The prefill cannot seed guide state: prefill results carry
  no `guide_urls`, and the merge runs only on the final load.

### C. Shutdown arming (main.py) — GAP, ported

- Arming is per-run: startup forces the in-memory
  `shutdown_after_recordings` flag off, so a saved True from
  an earlier run (including one left by a cancellation whose
  own save failed) never arms a fresh start; the next save
  writes it off to disk as well.
- `Persist::set_and_save_checked` makes the menu toggle, the
  disarm and the fire-time re-arm honest: the in-memory flag
  changes only when the save lands; on failure the value
  reverts and the toggle shows "The settings could not be
  saved. Check the free space and write permissions, then try
  again." (appended to all 13 catalogues from the Python
  translations).
- Both countdown fire paths (timer expiry and Shut Down Now)
  go through `shutdown_now_after_recordings`: disarm with a
  checked save, re-check for active recordings, pending DVR
  starts and catch-up preparation, and re-arm instead of
  shutting down when work appeared during the save.
- Cancelling the countdown announces the cancellation only
  when the disarm actually saved.
- Python re-runs the shutdown check from every work-drain
  hook (`_recording_work_released`); Rust's gate is evaluated
  on the 50 ms tick, which observes the same drains without
  per-path hooks. The preparing set is the tick's existing
  active + pending + catch-up-preparation count (PR #54 port).

### D/E. Catch-up outcome and truncated retries — GAP, ported

- `recording_library::archive_ended_early` mirrors Python:
  a catch-up capture is partial below 95% of the UNPADDED
  expected programme length; unknown, non-finite or
  non-positive expectations never count as early, and neither
  does a user stop. `classify_outcome` routes catch-up
  captures through it via the new
  `Outcome::catchup_expected_seconds`, wired in the app from
  the staged download's expected seconds.
- A truncated download that schedules a retry keeps its
  partial: `settle_truncated_partial` settles the part on
  disk at the download's destination (or the next free
  sibling) and retargets the retry at a fresh unique
  destination, whose row follows. Non-truncated retries keep
  the previous delete-and-retry behaviour.

### F. Recording library races (recording_library.py) — GAP, ported

- New `matches_media` helper (size + modified_ns).
- `remember` keeps a user-saved title when the previous index
  entry still describes the same file: the capture's late
  metadata write no longer overwrites a rename made while the
  file was already visible.
- `rename_title` prefers the current index entry when it
  matches the row's media; only the title changes.
- `trash` journals the latest index entry when it matches the
  row's media, else the row.

### G. Reminders (programme_reminders.py) — GAP, ported

- `acknowledge` and `save_alert_choice` take an `expected`
  snapshot and refuse when the stored row no longer equals
  the reminder the alert showed. The app passes the shown
  reminder at all four answer sites; a refused acknowledge
  drops the id from the seen set so the edited reminder can
  alert again.
- Python's `current_alert` revalidation and in-flight write
  suppression guard a threaded alert flow; Rust's alert flow
  is synchronous on the tick with the shown clone, so the
  snapshot guard covers the same hazard without a second
  mechanism.

### H. Live buffer (live_buffer.py) — ALREADY CORRECT

Rust's timeshift publish computes `ended` from the
pre-eviction rows and eviction retains the timeline by file
presence; there is no shared mutable timeline snapshot to
race.

### I. Buffered-channel restart (client_timeshift.py) — N/A

Rust has no direct resolve-live-url relaunch or manual-stop
restart path; restarts go through the normal
resolve-for-playback path with its generation guard.

### J. Channel list announce (channel_widgets.py) — N/A

The GTK selection-loss cycle has no Rust counterpart: Rust's
announce paths set Selected and Focused together.

### K. Menu button popup (client_ui.py) — N/A

Rust builds menus fresh per popup and holds no native item
handles across a popup, so there are no stale references to
clear.

### L. Saved searches + favorites — GAP, ported

- `favorite_collections::variant_entry(channel, station)`
  builds the per-stream selector entry (Python's helper);
  `selected_entry`'s ambiguous arm now calls it (behaviour
  unchanged there).
- `saved_searches::scan` indexes playable channels under
  their variant selector key when any rule requests it;
  scoped matches carry `channel_entries` (the variant
  selector, or a bare entry for a station-key match);
  unscoped matches exclude variant keys.
- The app resolves a match through
  `favorite_collections::resolve` when `channel_entries` are
  present, so acting on a result opens the exact stream the
  rule named.

### M. Catch-up dialog + recorder diagnostics — half N/A, half ported

- Dialog half N/A: the Rust Downloads window computes its
  detail text on the tick; there is no per-dialog log tailing
  or progress worker to gate on visibility.
- First diagnostic GAP, ported: `RecordingFinished` gains
  `first_diagnostic`, captured from the recording log's first
  error line for a failed capture; `download_failure_detail`
  prefers it, then the stderr tail, then the previous
  log-file read.

### N. Recorder settle (recorder.py) — equivalent in effect

Python runs the library remember and the log summary only
when the settle kept the output. Rust's finish path settles
through `publish_new_file` and remembers only a file that was
actually produced and settled; a capture that kept no output
produces no library entry, and the finished summary is built
from the settled path.

## Tests

New core tests: catch-up classification against the programme
length (`classify_outcome_judges_catchup_against_the_programme_length`,
plus direct `archive_ended_early` cases), title preservation
(`remember_keeps_a_title_saved_for_the_same_file`),
current-entry preference (`rename_and_trash_prefer_the_current_index_entry`),
reminder snapshot guards in both `acknowledge` and
`save_alert_choice`, and the saved-search variant scan
(`scan_carries_variant_entries_for_scoped_rules`).

One test-run note: the first full core-suite run during this
port reported the two new library tests failing. The failures
did not reproduce — the module run, a focused step-by-step
debug run, and two further full-suite runs were all green
(549 passed, 0 failed). The failing run overlapped other
cargo activity against the same target directory; the gate of
record is the Mac run below.

## Gate

Mac gate on port-pr55 at c7d16c3: fmt clean, clippy clean,
cargo test --locked --workspace 584 passed / 0 failed,
playlist parity PASS, msgfmt ×13 clean, git diff --check
clean — GATE-PASS. VM cross-checks: iptv-core suite 549
passed / 0 failed (two consecutive full runs), and
`cargo check` + `cargo clippy --all-targets` for
x86_64-pc-windows-gnu clean (the v0.4.51 lesson: Windows-only
arms are checked on this VM before release, since the Mac
gate never compiles them).

## Release note: v0.4.53 never published, v0.4.54 supersedes

The v0.4.53 release run failed its Linux leg at the workflow's
Gates step: the workflow runs clippy with `-D warnings`, and
two functions the port grew — `open_reminder_window`
(106/100 lines) and `finish_staged_download` (104/100) —
crossed the `too_many_lines` limit. The Mac gate ran clippy
without `-D warnings`, so the pedantic warnings passed there;
the gate script now mirrors the workflow's `-D warnings`.
Both functions carry a targeted
`#[allow(clippy::too_many_lines)]` with the reason, the same
pattern `poll_recordings` already uses. The v0.4.53 tag stays
as a tombstone; v0.4.54 carries the port.
