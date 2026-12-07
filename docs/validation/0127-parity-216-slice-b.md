# 0127 — Python v1.152.14 parity, issue #216 Slice B

GitHub issue #216 (Forgejo #112), Slice B: the casting batch plus
the per-session MPV subtitle session. Seven commits on
`parity-216-slice-b`, released as v0.4.57. Python behavior was the
spec for every item (caster_engine.py, casting.py, stream_proxy.py,
mpv_subtitle_adapter.py); each fix carries regression tests next to
the code it guards, and all receiver evidence is synthetic (fake
discovery, fake JSON-RPC, fake Cast and fake IPC servers).

## Fixed

1. **Kodi casting** — Kodi receivers are discovered over mDNS,
   offered in the Cast list with their own device kind, played and
   stopped through the existing JSON-RPC helpers on the cast
   worker. Tests: discovery shaping and fake JSON-RPC play/stop.
2. **Persistent Cast Connect** — Connect selects a receiver before
   anything plays (CastSession in core). Pressing Enter on a
   channel while connected routes the play to the receiver; local
   playback is handed over only after the receiver confirms, and a
   second channel switches the receiver instead of starting a
   second local stream. Stale completion tokens from an earlier
   selection are dropped. Tests: session state machine, handoff
   confirmation ordering, channel A-to-B switch.
3. **Native Sonos** — ZonePlayer discovery, group-coordinator
   play/stop, volume and grouping through the Sonos control
   endpoints, alongside the existing UPnP DIDL path. Speaker
   receivers get the proxy MP3 route (the TV-to-MP3 path), shared
   with the UPnP speaker plan. Tests: fake ZonePlayer topology,
   coordinator selection, MP3 plan selection.
4. **Bounded media probing** — cast source typing no longer
   guesses from the URL extension alone (an extensionless video
   stream was offered to receivers as audio/mpeg). A bounded probe
   decides from magic bytes first, then response headers; unknown
   sources are not defaulted to audio. Tests: probe decision table
   including extensionless video and audio fixtures.
5. **Chromecast ladder and frozen-receiver recovery** — casts try
   direct play, then the minimal HLS relay, before failing; the
   heartbeat now watches receiver playback position, and a frozen
   receiver gets one recovery attempt instead of sitting silent.
   The speaker MP3 route runs through the same proxy. The
   single-upstream-connection rule for exclusive providers is
   preserved. Tests: ladder ordering, relay engagement, frozen
   detection and the one recovery attempt.
6. **Per-session MPV IPC and subtitle speech** — each MPV launch
   gets its own IPC endpoint (named pipe on Windows, Unix socket
   elsewhere) instead of one fixed temp path, and the app attaches
   a consumer for the life of that player generation. Sub-text and
   secondary-sub-text observations are deduplicated and spoken
   through the same cue speech path as the built-in player; a
   failed IPC connect degrades to plain playback. Tests: endpoint
   uniqueness, duplicate suppression, player-exit teardown, failed
   IPC. The Windows named-pipe transport (kernel32 FFI in
   mpv_ipc.rs) is compile-checked by the Windows release leg.

## Recorded divergences (deliberate, tracked in issue #216)

- The HLS relay is minimal next to Python's full probe/TS-remux
  relay ladder; there is no native-HLS sibling attempt. The ladder
  covers direct, relay and the speaker MP3 route.
- Frozen-receiver recovery makes one attempt; Python retries
  indefinitely. One attempt plus a surfaced failure was judged
  safer than an unbounded silent loop; revisit if field evidence
  disagrees.
- MPV IPC observations feed subtitle speech only; they do not
  populate the cue review list the built-in player maintains.
- The pre-existing `cast_is_active` refusal sites (resume and
  buffer intercepts) were not individually re-audited in this
  slice; the Connect session state now exists for them to consult.
- All receiver evidence is synthetic. Physical receivers and the
  owner-heard NVDA pass remain pending under ADR 0004 and are not
  claimed by this note.

## Remaining

- Slice C: AirPlay/RAOP, tracked separately in issue #216.
