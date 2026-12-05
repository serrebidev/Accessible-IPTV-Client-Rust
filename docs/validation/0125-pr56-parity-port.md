# 0125 — Python PR #56 parity port

Python PR #56 (htibcsike, "Fix recording, playback, playlist and VOD
regressions") shipped as Python v1.152.14 (merge 1d35d2b1, base
123bacc0). Each change was judged against the Rust tree; verdicts
below. Ports ride in six commits on top of v0.4.54 (8907e85).

## Ported

1. **Casting request ownership** — `CastWorker::play` now returns a
   request token; `CastEvent::Played` carries it back. The app keeps
   the token in `pending_cast` and only the current request's
   completion may adopt or clear it; a superseded request's failure
   is logged but neither clears the newer pending cast nor reports
   over it. (Python: `test_old_cast_completion_cannot_disconnect_or_
   replace_the_new_channel`.) Rust test:
   `play_requests_carry_distinct_tokens`.
2. **Catch-up offset validation** — `shift_catchup_window` applies
   the offset to both endpoints or keeps the whole original window
   when the shift is not representable; used by the template
   expander, the path-style builder and the Xtream timeshift URL.
   Test: `invalid_archive_offset_preserves_the_unadjusted_window`.
3. **DVR finish semantics** — a late recorder result replaces the
   provisional "Stop timed out." failure, once, and the next
   occurrence is scheduled only when the job was not already done;
   scheduler-side start failures finish through
   `mark_finished_scheduler_error`, so a job canceled while starting
   stays canceled. Test:
   `late_recording_result_replaces_the_stop_timeout`.
4. **External player debounce** — a failed plain launch releases
   its debounce generation, so an immediate retry is allowed; a
   stale generation cannot release a newer launch's debounce.
   Test: `failed_plain_launch_can_be_retried_without_debounce`.
5. **Stalker favorites/history identity** — favorites key on the
   portal identity (`stalker:` + sha256 of the portal tuple) when
   one exists, legacy display keys otherwise;
   `resolve_legacy_keys` upgrades a stored legacy key only when
   every matching Stalker row resolves to the same portal key;
   toggling also removes the legacy alias; history matches Stalker
   rows under both keys and skips the URL comparison for portal
   keys; still-repeated labels gain a " — Variant {number}" third
   pass. Stored reminder rows keep matching through
   `legacy_channel_key`. Tests:
   `stalker_favorites_distinguish_same_name_rows_and_keep_safe_
   legacy_keys`, `history_labels_number_still_repeated_labels_as_
   variants`.
6. **Playlist dedupe + Stalker row parsing** — the merged-playlist
   dedupe key gains the portal identity, so same-name Stalker rows
   from one account no longer collapse; the Stalker mapper strips
   the name, requires `cmd` to be a non-empty string, and coerces a
   numeric genre id to text. Test:
   `stalker_rows_need_a_string_cmd_and_a_name`.
7. **Backup journal unlink** — `apply_pending` logs instead of
   raising when removing the journal fails after every file was
   written, so a completed restore is never reported as refused
   (the leftover journal replays the same restore next start).
8. **Provider EPG per source** — `ProviderEvent::Loaded` carries a
   per-account guide outcome (Some guides on an answered refresh,
   None on outright failure). The app keeps guides per account:
   success replaces (an account with its guide off contributes
   none), failure keeps, an account absent from the load loses its
   guides with its channels; the merged source list is rebuilt
   only when the map changes.
9. **Reserved category names** — `categories::group_tree_path`: a
   group whose first path part reads exactly like the localized
   "All Channels" or "Favorites" label takes a `category:` node
   key and a " — Playlist" display suffix in both category views,
   so it never shares the built-in node's selection. Test:
   `imported_categories_do_not_share_the_builtin_tree_nodes`.
10. **M3U VOD scoping** — series buckets key on (provider,
    playlist, lowercased title); flat URL dedupe keys on
    (category, provider, playlist). Tests:
    `m3u_series_folders_are_playlist_scoped`,
    `identical_movie_urls_in_two_playlists_both_survive`.
11. **VOD row labels** — the VOD items list runs the same label
    passes as the history lists (numbered source, then Variant),
    so same-name rows in one group can be told apart. The
    history-alias pass has no VOD counterpart (the window holds no
    favorites handle).
12. **Turkish guide fold** — `guide::fold_guide_text` folds
    without changing length (a char whose lowercase is not one
    char survives), and for a Turkish guide maps I→ı and İ→i
    first, so Find offsets stay exact. Test:
    `turkish_search_folds_i_pairs_without_shifting_offsets`.

## Already correct / not applicable

- **Backup directory sync (rest of #56 item 7)** — Rust
  `atomic_json` performs no directory sync, and its rename is the
  last fallible step, so Python's "failure reported after the
  commit is visible" mode cannot occur in `stage_restore`.
  Pre-existing divergence, unchanged: Rust never fsyncs the
  containing directory (a durability difference, not #56's
  reporting fix).
- **Live buffer lease/close** — the core buffer's acquire and
  release take the same mutex and `closed` is set inside the
  release critical section, so no admission window exists between
  the last release and the close; the app session mirrors this,
  and its `close()` is infallible by construction. Python's race
  needed the threaded admission gap Rust does not have.
- **Recorder completion protection** — Rust completion runs
  synchronously on the UI thread: `poll_finished` removes the
  recording, then classification, `recording_library::remember`
  and the staged-download finish all complete before any other
  code can consult `in_use_paths`; the library dialog and the
  recording queue read those paths only between ticks. Rust
  recordings write directly to their output path (the `.part`
  suffix belongs to staged downloads, which stay registered until
  their finish completes). The lease release is infallible and
  runs first.
- **Backup-restore gate** — `import_blocker` is checked before
  the dialogs and again at apply time; it counts every spawned
  recording until its finish is collected, unfinished downloads
  and pending catch-up preparation, and the apply path separately
  refuses while a DVR job is RECORDING/STOPPING. The Rust
  recorder has no separate starting/watcher states (spawn is
  synchronous), and there is no scheduler thread whose stop
  needs a boolean.
- **DVR scheduler start/stop race** — the Rust scheduler is
  tick-driven on the UI thread; there is no poller thread, stale
  stop event or join to mirror.
- **VOD catalogue scope invalidation** — the Rust VOD catalogue
  lives in its own window, built for the scope chosen when it
  opened (worker build generations); the main window's scope
  change does not mutate it. Python's bug was its single-window
  mode switch sharing scope state with the displayed catalogue.
- **VOD episode request identity** — already tokenized by build
  and navigation generations; Back, group changes and window
  close invalidate in-flight episode loads, and stale results are
  dropped in `poll_vod`. (Pre-existing divergence: episode errors
  surface as status text rather than Python's dialog plus Back.)
- **Reminder channel play off-thread** — the Rust reminder flow
  resolves synchronously on the tick behind the PR #55 snapshot
  guards; there is no worker lookup that could go stale.
- **Resume resolution** — Rust Continue Watching resolves against
  the loaded browser channels (`find_current`); the provider
  catalogue locator walk Python's `resolve_current` performs was
  never ported, so there is no cross-provider failure to isolate.
- **Learnings docs / Hungarian release notes** — Python-repo
  documentation only.

## Notes

- No `cfg(windows)` code was added or changed in this port, so
  the Windows-target check from the v0.4.51 lesson is not
  triggered; the Mac gate still compiles the full workspace.
- "Variant {number}" and "Playlist" already exist in all 13
  shipped catalogues with the Python translations; no catalogue
  changes were needed.
