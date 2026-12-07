# 0128 — Python v1.152.14 parity, issue #216 Slice C

GitHub issue #216 (Forgejo #112), Slice C: AirPlay/RAOP, the final
slice of the #216 rollout. Three commits on `parity-216-slice-c`,
released as v0.4.58. With this slice the implementation rollout
from the v1.152.14 parity audit is complete: Slice A (v0.4.56,
validation 0126), Slice B (v0.4.57, validation 0127) and Slice C.

## Scope: matched to Python's AirPlay, no wider

Python's AirPlay support is pyatv's RAOP client: audio-only
streaming to AirPlay receivers. There is no video AirPlay path (no
HTTP `/play`), no pairing flow and no password support in the
Python client, and the port matches that scope exactly. Anything
wider would be a new feature, not parity.

## Fixed

1. **RAOP discovery with Python's scan filter** — AirPlay
   receivers are discovered over mDNS (`_raop._tcp`) and offered
   in the Cast list with their own device kind. The scan filter
   follows Python's rule at the TXT level: a device is kept only
   when its RAOP service needs no pairing, because the app has no
   pairing flow. A password flag excludes the device, and an
   authentication method list of FairPlay or MFiSAP only is
   pairing by another name and also excludes it. Tests: TXT
   record shaping and the filter's accept/reject table.
2. **RAOP playback session** — the RTSP handshake (ANNOUNCE,
   SETUP, RECORD), the AES session key wrapped with RSA for the
   receiver, encrypted RTP audio streaming, TEARDOWN on stop, and
   a live reopen when the session drops. The RSA key wrap is why
   this slice adds one dependency, `num-bigint`, to the workspace;
   no other new dependency was needed. Tests: fake RTSP receiver
   covering the handshake order, encrypted packet shape, volume
   and teardown.
3. **Volume over SET_PARAMETER** — receiver volume rides the
   session's SET_PARAMETER command with pyatv's conversion
   (`30 * log10(level)` decibels), matching `audio.set_volume`.
   Volume exists only on the live session API: there is no
   standalone volume control for a discovered-but-idle AirPlay
   device, because pyatv exposes volume through the connected
   RAOP session and Python never controls it any other way.
4. **Cast worker wiring** — AirPlay joins the worker's discovery
   order alongside Chromecast, UPnP, Roku, Kodi and Sonos; play,
   stop and failure upkeep (a failed or ended session clears the
   active cast state) run through the same worker paths as every
   other receiver kind, including the persistent Connect session
   from Slice B.

## Judgment calls, recorded

- **Pairing is judged from the TXT record, not attempted.**
  Python/pyatv learns pairing requirements from the service's
  advertised properties during its scan; the port makes the same
  decision from the same TXT fields (`pw`, `am`) before ever
  connecting. A receiver that demands pairing is therefore
  absent from the list rather than failing at connect time,
  which is what Python's filtered scan presents to the user.
- **Volume is session-only** (see Fixed 3). Extending volume to
  idle devices would invent behavior Python does not have.

## Evidence

All receiver evidence for this slice is synthetic: fake mDNS
records, a fake RTSP receiver and fake RTP capture. No physical
AirPlay receiver was available. Physical receivers and the
owner-heard NVDA pass remain pending under ADR 0004 and are not
claimed by this note — the same standing pending items that
closed Slices A and B.

## Rollout close

Issue #216's implementation work is complete with this release.
What remains open is not #216 implementation work: the
owner-heard NVDA acceptance lane (issue #86, ADR 0004), physical
receiver verification, and the recorded divergences from Slice B
(minimal HLS relay, one-attempt frozen-receiver recovery,
speech-only MPV observations, and the `cast_is_active` refusal
sites not individually re-audited), which stay documented in
validation 0127 and the parity ledger as residuals for future
field-driven work.
