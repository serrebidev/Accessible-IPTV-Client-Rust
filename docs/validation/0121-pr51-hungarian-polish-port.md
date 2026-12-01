# 0121 — Python PR #51 port: Hungarian polish

Python PR #51 (htibcsike, "Polish Hungarian localization for
v1.152.8"), squash-merged on Forgejo as 4015add9 and shipped as
Python v1.152.9, revised the Hungarian text for the partial EPG
import feature. Ported to the Rust client under Brandon's
cross-version parity rule; ships as v0.4.47.

## Ported

- `locale/hu` iptvclient strings (2): "Partial EPG Import" and
  "The EPG import loaded {loaded} of {total} sources. The
  programme guide may be incomplete." — both are PR #48 strings
  the Rust catalogue already carried; the Hungarian msgstr of
  each now matches the Python post-#51 text exactly (verified
  by parsing both catalogues and comparing the decoded values).
  The po diff is exactly the Python diff: 2 lines.
- Hungarian help (1 paragraph): the new partial-import
  paragraph (a manual import reports how many sources loaded;
  a failed source keeps its previously stored data, which may
  be stale) inserted after the manual-import paragraph in the
  `{#import-epg}` section of `docs/help/hu.md`, at the same
  anchor as in Python. The Rust subset carries both neighbour
  paragraphs verbatim, so the insertion is exact.

## No counterpart

- The `release_notes.po` revision (the Hungarian text of the
  Python v1.152.8 note): Rust has no release_notes catalogue,
  as recorded in 0117, 0119 and 0120.

No other language changed; no new msgids; no code changed.

## Gate

Recorded 2026-12-01 on the final tree: `cargo fmt --all --
--check` clean; `cargo clippy --locked --workspace
--all-targets -- -D warnings` clean; `cargo test --locked
--workspace` 572 passed / 0 failed (unchanged count — text
only); playlist parity PASS against the a29ad9a3 checkout;
`git diff --check` clean; `msgfmt --check` clean on all 13
catalogues. The two revised Hungarian strings were verified
byte-for-byte against the Python post-#51 catalogue by parsing
both files and comparing the decoded values.
