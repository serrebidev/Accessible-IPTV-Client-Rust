# 0126 — Python v1.152.14 parity, issue #216 Slice A

GitHub issue #216 (Forgejo #112) collected the independent
Python-to-Rust parity audit against Python v1.152.14 (64efe0f) and
Rust v0.4.55 (ad11b4a). Slice A closes the non-casting items in
twenty commits on `parity-216-slice-a`, released as v0.4.56.
Python behavior was the spec for every item; each fix carries
regression tests next to the code it guards.

## Fixed

1. **Bundled FFmpeg** — `ffmpeg` is resolved through a new core
   resolver: the copy bundled beside the executable first, then
   PATH. All three release packages bundle a pinned FFmpeg
   (Windows/macOS binaries, Linux via the package step), and the
   release workflow verifies the bundled binary runs before
   upload. Recording, archive capture, clips and subtitle
   extraction no longer depend on a system FFmpeg on a clean
   install. Tests: resolver precedence and fallback tests in core;
   package verification steps in `release.yml`.
2. **Playback recovery** — the playback session now detects
   clustered short stalls (Python's choppy rule: episodes of at
   least 1.25 s, four inside 60 s, 20 s cooldown, only after
   playback has started), treats an unsolicited VLC `Stopped`
   after start as "stream stopped unexpectedly", and grows the
   cache only for adjust-buffer causes (prolonged buffering,
   choppy cluster, playback error, AV stall). Half-second
   openings, rollover budget and cache, the 1.0x rate rule and
   the Dispatcharr live exemption are unchanged. Tests: fake-clock
   session tests for each case, including user stop and rollover
   producing no growth.
3. **Portable DVR and reminder discovery** — the schedule and
   reminders are discovered in the per-user store even when the
   settings file is portable, matching Python's
   `get_dvr_schedule_path`. A beside-config store is used when it
   is the only one; when both exist and differ, neither is
   overwritten and the collision is reported. Tests cover
   per-user only, portable only, both present, and neither.
4. **Parity gate re-pin** — `tools/check-playlist-parity.py`, the
   pull-request workflow and the fixtures now pin Python 64efe0f
   (v1.152.14); the goldens changed only in their revision
   headers after review of the PR #52/#55/#56 playlist changes,
   and a wrong reference HEAD still fails the checker. New
   Dispatcharr fixtures pin catch-up advertising (XC-tagged vs
   plain URLs) and EPG history retention.
5. **Continue Watching through the stored locator** — a saved
   Xtream movie or episode resolves through its stored provider
   locator on a worker thread when it is not in the loaded
   browser rows; local recording directories resolve lazily off
   the GUI thread; stale worker completions are dropped and a
   temporary provider failure is not reported as missing content.
6. **Windows Automatic language** — Automatic mode now asks
   Windows for the user UI language first (`GetUserDefaultUILanguage`
   / `GetLocaleInfoW` via FFI, as Python does), then falls back
   to the POSIX environment chain. Explicit language choices are
   untouched. Tests: environment-chain tests; the Windows FFI
   path is compile-checked by the Windows release leg.
7. **Help topics** — Saved Programme Searches has its own unique
   help anchor in the English guide and in all 13 translated
   guides, so F1 no longer lands on the Notification History /
   Favourite Lists section. `tools/check-help-topics.py` gates
   topic coverage, duplicate anchors and untranslated
   placeholders, and runs in the release workflow.
8. **Legacy subtitle decoding** — BOM-less legacy files decode
   in the UI language's codepage (cp1252/cp1251/cp1250 family,
   keeping the Hungarian double-acute second opinion), and the
   entity decoder now covers the full named HTML entity set.
   Fixture tests: cp1252, cp1251 and cp1250 files under matching
   UI languages, and a named-entity cue. Recorded divergence:
   Python detects the encoding with chardet; Rust selects by UI
   language, which matches Python's spoken output for files in
   the user's own language and can differ for foreign-language
   legacy files under a different UI language.
9. **Localized accessible names** — hardcoded accessible names
   such as Stream URL and Programme Guide now go through the
   translator.
10. **Restore durability** — restore-apply writes sync the
    containing directory on POSIX after the rename, matching
    Python's scope exactly (file sync was already at parity;
    the staged journal remains best-effort, as in Python).
11. **Async backup export** — export snapshots its inputs and
    runs crypto and file I/O on a worker; concurrent exports to
    the same destination are race-safe (the failure mode behind
    the Python suite's WinError 5 baseline). Restore rechecks
    active work before applying.
12. **Reminder Open Channel on a worker** — the catalogue lookup
    runs on a cancellable worker and results are dropped after a
    playlist or channel change, as in Python.
13. **Updater handoff guard** — the update install offer and
    handoff stay pending while recordings or downloads are
    active, are rechecked after download, and close through the
    app-owned path instead of the generic forced close, so a
    recording finalizing through FFmpeg is not cut off.

## Evidence limits

- Windows FFI (item 6) and the Windows/Linux FFmpeg packaging
  (item 1) are first compile- and run-checked by this release's
  own workflow legs and Verify steps.
- VOD lookup errors remain in-dialog status text; the
  announcement/focus behavior was checked synthetically only.
- Owner-heard NVDA acceptance and physical casting receivers
  remain pending, as before; they are not claimed by this note.

## Remaining for later slices

- Slice B: persistent Cast Connect with receiver-confirmed
  handoff and channel switching, Kodi discovery/dispatch,
  native Sonos, bounded media probing and the
  direct/remux/transcode ladder, frozen-receiver recovery, and
  the per-session MPV IPC subtitle consumer.
- Slice C: AirPlay/RAOP, tracked separately in issue #216.
