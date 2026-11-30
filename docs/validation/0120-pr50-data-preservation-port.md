# 0120 — Python PR #50 port: data preservation

Python PR #50 (htibcsike, "Preserve guide, recording and backup
data"), merged on Forgejo as 33c4894f and shipped as Python
v1.152.8, fixed ten data-preservation defects. Ported to the
Rust client under Brandon's cross-version parity rule; ships as
v0.4.46. (It was prepared as v0.4.45, but a help catch-up
release took that number on Forgejo main while this port was
in flight — published 2026-11-30 with run 46522059050 green —
so this port renumbered to v0.4.46 and rebased onto it.)
Data compatibility both ways is unchanged: no persisted
file shape changes (config normalization rewrites the source
lists to the same entries Python's loader keeps).

## Ported

1. Archive download destination taken during capture (fix 1).
   Both Rust settle points published with a replacing rename:
   the archive downloader (`downloads::run_download`) overwrote
   the interloper and deleted the `.part` file when the rename
   failed; the staged catch-up finisher
   (`finish_staged_download`) overwrote and fell into its retry
   branch when the rename failed. Both now publish with
   `recording::publish_new_file` (exclusive). A failed
   publication preserves the other program's file, keeps the
   finished download at its `.part` path, and reports that path
   (Downloads row destination and the completion notice), as
   Python's settle does. Regular recordings write their reserved
   final path directly in Rust, so they have no settle step.
   Tests: `settle_keeps_both_files_when_the_destination_was_taken`,
   `settle_publishes_to_a_free_destination`; the `DownloadEvent`
   result now carries the settled path.
   The new settle test caught a real pre-existing bug on the
   Windows CI leg (run 46530473202): `publish_new_file`'s
   Windows arm was a plain rename, and std's Windows rename
   replaces an existing destination, so the exclusive contract
   never held on Windows — for downloads or for the PR #46
   excerpt export. The Windows arm now hard-links first and
   falls back to an exclusive create plus a byte copy, exactly
   like Python. The v0.4.46 tag therefore moved to the fix
   commit and the release was re-dispatched.
2. Legacy backup size limit (fix 3).
   `settings_backup::export_settings` checked only the plaintext
   length; base64 growth could push the encrypted envelope past
   the import limit and strand the backup. The final envelope is
   now checked against the same limit (the bundle export already
   did this). Test: `legacy_export_checks_the_encrypted_envelope_size`
   via a limit-parameterized internal export.
3. Invalid announcement level (fix 5). Two layers in Rust:
   serde_json refuses a `1e309` literal outright ("number out of
   range"), so the config loader now retries a failed parse with
   overflowing number literals quoted as strings (Python's json
   reads them as infinity; the coercion helpers parse strings
   back, infinity included), and `normalize` treats a non-finite
   level as invalid, resetting it to the default 2 — the rest of
   the config untouched in both layers. Tests:
   `non_finite_announcement_level_recovers_without_losing_the_config`
   (including a "1e309" inside a string value staying text).
4. Source-list normalization (fix 9). `Config::normalize` (which
   runs on load and on save, as in Python) now rewrites
   `playlists` to its valid entries only — non-empty strings and
   provider records, order preserved, anything else dropped, a
   non-list container emptied — and `epgs`/`epg_urls` keep only
   string entries instead of stringifying numbers and booleans.
   Test: `source_lists_normalize_like_python_pr50`.

## Already correct in Rust

- Commit an XMLTV source only after validation to EOF (fix 2).
  Rust parses each source completely before any store write:
  the gzip decode reads to EOF (a corrupt footer fails the
  source), `parse_xmltv_checked` must succeed, and only then
  does `import_source` run. The damaged-stream cases in
  Python's new test cannot publish partial data here. One
  structural difference stands: `import_source` commits in
  batches (the recorded audit-0067 performance design), so a
  mid-import SQLite failure can leave earlier batches in place
  where Python now rolls the source back; the failure modes
  PR #50 targets (damaged XML, damaged gzip) are parse-side
  and cannot reach the store.
- Roll back a programme-only source (fix 6). `run_epg_load`
  already refuses a parsed guide with no channel definitions:
  it is counted as a failed source ("guide defined no
  channels"), never imported, never merged — the same end
  state as Python's rollback.
- Zero-length or reversed slots (fix 8).
  `PendingProgramme::finish` resolves the stop (stop, else end,
  else length/duration) and drops the programme unless
  stop > start — before any store write or overlap deletion,
  which is exactly where Python now checks.
- Concurrent legacy exports (fix 7). No shared fixed temp name
  exists in Rust: `Config::save` and the restore writer use
  unique per-write temp names (pid + timestamp), and the legacy
  export itself is a pure bytes function whose caller writes
  the destination directly.
- Corrupt envelope field types (fix 10). `import_settings`
  already reads `salt` and `data` through `as_str`, so a
  non-string field yields "Wrong password or damaged backup."
  and leaves the current settings untouched.

## No counterpart

- Hungarian v1.152.7 release-note restore (fix 4): Python's
  `release_notes.po` has no Rust counterpart (recorded in 0117
  and 0119); Rust does not translate changelog titles.
- Python's `docs/learnings` additions: no Rust counterpart, as
  with every earlier port.

No new translatable strings: the port reuses the existing
"Download complete" notice and Downloads row texts.

## Gate

Recorded 2026-11-30 on the final tree (the port, release-prep
and gate-fixes commits on top of Forgejo main dda45e0, plus the
renumber commit):
`cargo fmt --all -- --check` clean; `cargo clippy --locked
--workspace --all-targets -- -D warnings` clean (fallout fixed
in the port's own code: `normalize` split so the source-list
rule lives in its own method, a backticked name in the lenient
parser's doc, a type alias in the downloads tests);
`cargo test --locked --workspace` 572 passed / 0 failed
(iptv-core 527, iptv-app 25, iptv-vlc 9, remaining suites 11 —
the baseline 567 plus the five new tests named above);
playlist parity PASS against the a29ad9a3 checkout;
`git diff --check` clean; `msgfmt --check` clean on all 13
catalogues (no new strings in this port).
