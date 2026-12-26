# Build and test on Scaleway

Use this workflow for daily Cargo checks, the history smoke, and the CASS
integration gate. Connect to the owner's Scaleway host and work in the
sibling CASS, FAD, and Frankensearch checkouts under `~/decomp-wave-f`.
Use `~/.local/bin/cass-dev`; if that entry is missing, invoke the CASS
checkout's `scripts/dev` with Bash.

## Choose the target

1. Run `cass-dev plan auto` from the edited checkout. The router compares
   tracked and untracked changes against HEAD unless `CASS_DEV_BASE` is set.
   When the checkout has unrelated edits, plan or select the target for
   your task explicitly.
2. Run `cass-dev check` or `cass-dev test` with that target. Examples:
   `cass-dev check codex` for the FAD parser, `cass-dev test writer` for the
   Quill writer, `cass-dev test quill reader` for a focused tokenizer/reader
   run, and `cass-dev test index simd::tests::` for SIMD on the Linux host.
   Use `cass-dev --help` for the current target list.
3. Select `full` when a shared manifest, the database schema, or the Viewer
   protocol changes. Inspect the test count for a filtered run: an exit
   code of zero with no matching tests does not validate the change.

Use `cass-dev build viewer` for the Viewer binary, `cass-dev build text`
for the Codex-to-Quill development product, and `cass-dev build full` for
the shipping CLI. The text workspace links the working FAD checkout and
Quill. Keep the full CASS Git pins and dependency guards intact when
working on that profile.

## Exercise the corpus

Run `cass-dev smoke` for Codex ingestion, canonical replay, or lexical
publication changes. An unfiltered `cass-dev test auto` also invokes the
smoke for the relevant targets.

Use the owner-provided test corpus or set `CASS_DEV_CORPUS` to an approved
fixture. Keep the live archive and installed binaries out of this workflow.
The smoke uses a fresh data directory. Its summary must report a hit for
each expected session, the expected live document count, and zero inserted
messages on the repeat import. For interoperability, set
`CASS_DEV_FULL_CONSUMER` to the full binary built for the candidate. The
smoke also checks that search leaves the published Quill manifest intact.

## Cache and handoff

The router owns the host-wide Cargo lock, `sccache`, and the persistent
per-checkout target directory. Keep using its dev target across tasks.
Use `CASS_DEV_MODE=verify` for the non-incremental acceptance target.
Run one Cargo invocation at a time; a command queued on the host lock should wait
rather than be started again. If a diagnostic requires direct Cargo, take
the same lock with `flock --close` using the path configured by
`CASS_CARGO_LOCK` in `scripts/dev`.

Run `cass-dev gate` for full CASS admission and retain its stage log.
For a filtered gate, pass the filters to `scripts/gate.sh` under the same
host lock. The router saves logs and JSON receipts for `check`, `test`,
`build`, and `graph` in `dev-receipts`. Reuse a receipt only when the
working snapshot stayed stable and the target, mode, filter, toolchain,
and provider snapshot match the candidate.
