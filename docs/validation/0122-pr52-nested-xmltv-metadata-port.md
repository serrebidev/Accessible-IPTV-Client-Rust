# 0122 — Python PR #52 port: ignore nested XMLTV metadata

Python PR #52 (htibcsike), merged as 6666553c and shipped as
Python v1.152.10, restricted the XMLTV importer to records
that are immediate children of the `<tv>` root: nested
extension metadata can reuse the `channel`/`programme`
element names, and reading it as records could rename
existing channels, delete their schedule, or mark a source
with no actual channel definitions as successful. Ported
under Brandon's cross-version parity rule; ships as v0.4.48.
The PR's Hungarian release-note restore is Python-specific
and has no Rust counterpart, as recorded before.

## The Rust gap

`parse_xmltv_inner` tracked element depth but used it only
for the root check: `start_element`/`end_element` fired for
`channel`/`programme` at any depth, and field captures
(`title`, `desc`, `display-name`, `length`, `duration`,
`sub-title`, `episode-num`) fired at any depth inside an open
record. A nested channel placed before the real definition
(metadata blocks usually come first) won the
first-definition-wins rule and renamed the channel; a nested
programme replaced the pending one; a metadata-only guide
produced channels, so the load's zero-channel refusal never
engaged.

## The port

- Record starts now require depth 2 (direct child of the
  root) and record ends depth 1 after the decrement; field
  starts require depth 3 and field ends depth 2 — the same
  direct-child semantics Python's importer applies at both
  levels (its record fields come from direct-child lookups).
- Regression test `nested_metadata_records_are_ignored_like_python_pr52`
  mirrors both Python tests — the metadata-only guide yields
  no channels or programmes, and nested copies (nested channel
  before the real one; both namespace shapes) leave the direct
  records intact — plus a programme nested inside a real
  programme, which can no longer replace it or lend it a
  nested title.

## Gate

Run on Brandon's MacBook Air (heavy-compute routing), tree
d38a95b: `cargo fmt --all -- --check` clean; `cargo clippy
--locked --workspace --all-targets -- -D warnings` clean;
`cargo test --locked --workspace` 573 passed / 0 failed
(572 + the new test). Playlist parity PASS against the
a29ad9a3 checkout; `msgfmt --check` clean on all 13
catalogues (run on the Mac; no catalogue changed); `git diff
--check` clean.
