# cass-text

Codex rollouts → CASS SQLite archive → Quill keyword search. The binary uses
the Codex provider, the same redacting canonical mapper as CASS, and the
shared lexical writer. It does not link the connector registry, semantic
models, reranker, or legacy Tantivy support.

## Scaleway workspace

For target selection, Cargo and smoke commands, follow
[Build and test on Scaleway](../../docs/dev-scaleway.md).
`tools/cass-text/Cargo.toml` is the development workspace for the narrow
product. Its local FAD patches keep Codex, SQLite, token accounting, and
normalized types on one source identity. The main CASS manifest and its
Git pins remain the build contract for the full product.

For manual use, pass the same `--data-dir` to both commands:

```bash
./cass-text --data-dir ~/cass-text-codex index --codex-home ~/.codex
./cass-text --data-dir ~/cass-text-codex search 'test'
```

First import claims an empty directory. Later imports are bound to the
same Codex directory. The indexed archive is additive: an absent source
file is not a deletion request. Each scan replays its canonical rows into
Quill under stable identities, so retries can finish an interrupted import.
The full `cass search --mode lexical --data-dir ~/cass-text-codex ...`
also reads this archive. To include that consumer in an automated smoke,
set `CASS_DEV_FULL_CONSUMER` to the absolute path of a built full binary.
Search hydrates up to 4,096 characters of each hit from read-only canonical
SQLite while holding the index read lock.

The narrow product does not replace the full indexer's watch, recovery,
semantic, or multi-provider workflows.
