# TurboVec and SQLite: architecture notes

## The core idea

TurboVec normalizes and rotates vectors, quantizes each coordinate to 2, 3,
or 4 bits, and arranges codes in 32-vector blocks for SIMD scoring. Upstream
1.1.2 defaults to staged search for eligible 2- and 4-bit indexes of at least
32,768 vectors: a sign-plane scan builds a shortlist, later stages refine it,
and finalists receive the full compressed score. Approximation comes from both
quantization and candidate pruning. The classic full compressed scan remains
available and is the fallback for smaller indexes, 3 bits, and unsupported
CPU/dimension combinations.

TurboVec also supports TQ+ coordinate calibration. The current `turbovec0`
table is uncalibrated; adding calibration requires an explicit lifecycle for
sampling, freezing, persistence, and later inserts.

`IdMapIndex` adds stable `u64` IDs, online inserts, swap-and-pop removal, and an
ID allowlist. `turbovec0` uses it for SQL metadata, tenant, ACL, or FTS
filtering. The mask can skip 32-row blocks with no eligible IDs.

## Why a virtual table

A SQLite virtual table is both a planner protocol and a transaction participant:

- `xBestIndex` selects usable constraints and describes cost and ordering.
- cursor callbacks execute scans and KNN results.
- `xUpdate` handles writes.
- `xBegin`, `xSync`, `xCommit`, and `xRollback` join SQLite's transaction.
- savepoint callbacks keep nested rollback consistent with in-memory state.
- `xShadowName` identifies extension-owned implementation tables.

`turbovec0` consumes `embedding MATCH ?`, integer `rowid IN (...)`, and a
candidate count. With `ORDER BY score DESC LIMIT n OFFSET m` it requests
`n + m` candidates and leaves the offset to SQLite. An explicit hidden `k`
takes precedence and leaves ordering and pagination to SQLite. Either the
query or `k` can come from an outer join loop. Point rowid lookup and full
rowid scans support ordinary operations such as `DELETE` and `count(*)`.

SQLite offers each join order to `xBestIndex` in turn, and in some of them the
query vector is not yet in scope, so the `MATCH` arrives unusable. The module
declines those orders rather than failing the statement, leaving SQLite free to
find the order that works. The cost is that a statement no order can serve
reports SQLite's generic "no query solution" instead of a tailored message; the
benefit is that `queries q join v on v.embedding match q.embedding and v.k = n`
plans at all. When the planner can see the `k` or `LIMIT` value, the module
reports it as the plan's row count so surrounding joins are sized correctly.

SQLite presents `IN` to `xBestIndex` as an equality constraint. The module uses
SQLite's all-at-once IN API to receive every rowid list in one cursor call.
It intersects those lists, drops IDs without vectors, and hands the remaining
IDs to `IdMapIndex`. In a single-table LIMIT search, rowid equality also
restricts the search. With explicit `k`, SQLite applies scalar equalities
after ranking because a parameter and a join key can look identical to
`xBestIndex`. Pushing the join key into the search would give each outer
row its own candidate budget and change the result with join order.
Search selects candidates within the allowed set, so disallowed rows cannot
consume the shortlist. Staged search can still miss a higher-scoring allowed
row; the classic route computes exact top-k under the compressed score.

Allowlist speed depends on physical locality. Clustered IDs leave whole
32-vector blocks empty and can avoid most scoring. Widely scattered IDs may
touch nearly every block, so the filtered query can cost as much as a
full compressed scan plus selection. Correctness does not depend on locality.

## Persistence

```text
turbovec0 virtual table
    ├── IdMapIndex, loaded when first needed (per SQLite connection)
    ├── <name>_info      storage format, dimensions, bit width, generation,
    │                    byte length, row count, delta bytes and operations
    ├── <name>_ids       one row per rowid
    └── <name>_chunks    4 MiB base chunks plus committed delta batches
```

Connecting reads the `_info` row and nothing else. The index loads on the
first nearest-neighbor query, or when a commit must compact. Rowid lookups,
full rowid scans, `count(*)`, and insert conflict checks read `_ids` until
then. A loaded index answers them itself, as before.

`xUpdate` writes `_ids` inside the caller's statement, so SQLite rolls it back
with the statement, savepoint, or transaction, and its rows always match what
the transaction has done. A write with no index loaded checks and updates
`_ids`, appends the change and its float32 vector to the change log, and does
not touch the index. A savepoint rollback in that state only truncates the log.
A search inside such a transaction loads the committed index and replays the
log first. A base under 1 MiB loads on the first write instead, since every
commit rewrites it anyway.

With the index loaded, `xBegin` starts an empty change log and `xSavepoint`
records only its current position. Insert-only rollback removes appended
rowids in reverse order. Ordinary deletes and replacements take no full-index
checkpoint. If SQLite actually rolls back a destructive savepoint, the module
drops the warm copy; the next use reloads the committed index and replays the
retained prefix. A full transaction rollback does the same after SQLite has
rolled back shadow writes. The only eager-checkpoint fallback is a mixed
transaction on a base under 1 MiB that bulk-loaded without retaining raw
vectors before its first delete or replacement. Every insert after that point
keeps its vector, so the checkpoint precedes every destructive change and a
rollback past it has only appends to undo.

At `xSync`, changes are encoded in one checksummed delta BLOB. A delete stores
its rowid; an insert or replacement stores its rowid and source float32 vector.
Negative chunk IDs keep these batches separate from non-negative base chunks.
The byte length becomes a negative marker while deltas exist, which makes
0.1.5 and older fail closed instead of ignoring newer state. `_info` carries
the row count and the delta byte and operation counts, so a commit decides
between a delta and a compaction without the index; only a compaction loads
it. Loading an index deserializes the base, replays delta batches in
generation order, and checks the result against the `_info` row count.

Cold loads and warm catch-up compare row, byte and operation counts against
`_info`. Dropping the first of two replacement batches preserves both the row
count and the final generation. The delta totals catch that loss.

The row count lives in `_info` rather than being counted from `_ids` because
every commit and every planner estimate needs it, and counting `_ids` walks its
whole B-tree: 7.7 MiB at a million rows, against one row. `PRAGMA
integrity_check` compares the counts, `_ids`, and the index.

### Storage format and upgrades

0.2.0 kept its metadata in `<name>_meta` and had no `_ids`. 0.3.0 still opens
that layout, loading the index on connect as 0.2.0 did. The first commit
that writes to it upgrades it, inside the same transaction: it creates `_info`
and `_ids`, fills `_ids` from the loaded index, and deletes the `_meta` row.
The chunk and delta formats do not change. A rolled-back commit rolls the
upgrade back too. Reads alone never upgrade.

Deleting the `_meta` row is what makes 0.2.0 refuse the upgraded index. Every
0.2.0 code path reads that row first: connecting, the generation check before
each read and each write transaction, `turbovec_info()`, and the integrity
check. A 0.2.0 connection that was already open fails at its next statement
instead of writing rows that `_ids` would not record. The error is SQLite's
"Query returned no rows". Changing what a `_meta` column means would not have
been enough: an open 0.2.0 connection reads only `generation` before writing a
delta, and its delta write accepts any byte length. Deleting the row also needs
no schema change to an existing table inside the commit. The upgraded index
keeps an empty `_meta`. A new index never creates one. Rename and drop only
operate on the active layout. For a current index they leave `_meta` alone,
since it could be an application table. This can leave an empty legacy
`_meta` at the original name after an upgraded index is renamed or dropped.

`_info.format` is 1. A later build that must be refused by this one raises it,
and this build then reports the unsupported format by number.

When deltas reach 25% of the base bytes (with a 16 MiB floor)
or 25% of the current row count (with a 10,000-operation floor),
`IdMapIndex::write_to_writer` streams the current index into the existing 4 MiB
base chunks and removes every delta. Small indexes compact immediately. SQLite
errors survive the writer interface, and a guard preserves the application's
last-insert rowid on both success and failure.

The byte budget is additionally capped at the base image. Base size is not
proportional to row count: a high-dimensional index carries a fixed rotation and
codebook cost, and an *empty* 1,536-dimension base already serializes to
1.67 MiB. Against a flat 16 MiB floor that let a few thousand rows sit as raw
float32 deltas several times larger than the 4-bit base describing them, paid
again on every cold open. Capping the budget at the base keeps deltas from
deferring more work than the rewrite they are avoiding, and leaves the
small-commit behavior on a large index untouched.

Reads check chunk IDs, types, and lengths against metadata before any content is
loaded, so impossible length metadata is rejected without ever sizing an
allocation from it. The chunks themselves are then streamed into TurboVec's
loader through incremental BLOB I/O rather than assembled into a buffer first:
`IdMapIndex::from_bytes` copies whatever slice it is handed, so materializing the
image kept two full copies alive for the length of the open.

Every committed write increments `generation`. A reader checks this cheap value
before using its cache. When only delta batches have appeared since its own
generation it replays those and keeps its warm index; otherwise it rebuilds. The
base image is unchanged if the newer batches start exactly one generation after
the reader and continue without a gap to the current generation. A compaction
would have consumed a generation and removed all earlier batches. This also
covers the first delta after a compaction. The reader takes its index out of
the cache during replay and restores it only after a successful catch-up.
The shadow tables remain normal SQLite storage, so WAL, backup, atomic
commit, and crash recovery stay SQLite's job.

The reference BLOB functions are the simplest oracle, but each mutation and
search deserializes the full BLOB. The virtual table keeps the index warm and
persists it once per transaction.

## Existing extension contrast

`sqlite-vss` wraps Faiss and normally persists a serialized Faiss index BLOB.
It supports trained Faiss structures, but the project now points users toward
`sqlite-vec`. `sqlite-vec` is dependency-free C, stores vectors and mappings in
chunked shadow tables, and runs its own exhaustive distance scan.

TurboVec's SQLite shape is closer to `sqlite-vec`: block scanning and
SQLite-owned chunk storage. Its differentiator is aggressively compressed,
rotated codes and architecture-specific SIMD kernels, with quality controlled
by bit width.

## Safety and distribution choices

- The module and resource-heavy BLOB functions are `DIRECTONLY`, keeping them
  out of schema objects, views, and triggers unless that is deliberately
  revisited.
- Dimensions, bit widths, rowids, vector lengths, serialized structure, and
  result conversions are checked before reaching the core.
- Rust panics are caught at C callback boundaries; unwinding may not cross the
  SQLite ABI.
- Loadable builds export conventional `sqlite3_extension_init` and named
  `sqlite3_turbovec_init` entry points. Static release archives export only the
  named entry point, avoiding collisions with other statically linked
  extensions.
- The build produces native dynamic and static libraries per OS/architecture.
  SQLite's stable extension ABI avoids tying the loadable library to one SQLite
  release.
- The extension writes v8 revision 1 and reads v7 revision 2 as well.
  Load rejects another magic or revision before deserialization, and
  `turbovec_info()` reports the actual persisted base header. A delta-only
  commit retains that header; a compaction writes v8. The scalar BLOB writer
  also writes v8. These use upstream's native readers and writer, with no
  separate conversion framework in the SQLite extension.

Rusqlite 0.40 does not expose savepoint, shadow-name, or integrity module
callbacks through its builder. This crate pins 0.40.2 and locally fills those
callbacks in its `sqlite3_module`. That small compatibility seam should be
removed when Rusqlite exposes them. `xIntegrity` is appended past the end of
Rusqlite's struct, which is only correct while that struct stops at
`xShadowName`; `libsqlite3-sys` arrives transitively, and a version that grew
the struct would turn the appended field into bytes SQLite never reads and stop
`PRAGMA integrity_check` from reaching `turbovec0` with no diagnostic at all. A
compile-time offset assertion fails the build instead. Its configuration wrapper also omits the
variadic value required by `SQLITE_VTAB_CONSTRAINT_SUPPORT`, so this crate
calls that host API-table function directly.

## Current limits

- Contentless table only: callers keep documents and raw vectors separately.
- Explicit rowids. Insert, delete, and `INSERT OR REPLACE` are supported;
  ordinary `UPDATE` is not.
- Small commits append operation batches, but compaction still traverses the
  complete index, and actual destructive savepoint rollback still materializes
  the full base image.
- The first search on a connection still loads the whole base image, and
  holds one full copy of the byte image alongside the index built from it,
  because TurboVec's loader reads its input into an owned buffer. A constructor
  that consumes a `Vec<u8>` would remove the last copy.
- Delta inserts and replacements retain raw float32 vectors until compaction;
  deletes retain only rowids.
- Rowid lookups accept values SQLite can convert to non-negative integers
  without rounding. Writes require SQLite INTEGER rowids. Express metadata
  filters as a rowid subquery.
- No automatic content triggers or WASM build.
- A long-running crash/fuzz campaign remains release work.

## Next performance work

1. Share immutable committed indexes across pooled connections. A prototype
   made later 20,000-row, 1,536-dimensional loads about 20x faster, but changes
   to shared-state layout destabilized the `INSERT OR FAIL` savepoint contract.
   Require a minimal ABI reproducer before retrying it.
2. Add native changed-unit serialization to TurboVec so compaction can merge
   compressed blocks without visiting the whole index.
3. Make the serialized form directly or lazily searchable so a one-shot CLI
   does not pay a full transform before its first query.
4. Fit the TQ+ calibration. Every `turbovec0` index is uncalibrated today, which
   TurboVec measures at roughly 2.5 pp R@10 on average and up to 8.7 pp on the
   most anisotropic data — the largest single recall lever available. The
   extension already sees raw float32 vectors on insert, so a reservoir sample
   held in `_meta` and a `calibrate` at the next compaction would fit the
   existing generation machinery. `calibrate` re-encodes every stored row, so
   the sampling, freezing, and re-calibration policy needs deciding first, and
   the checked-in GloVe gate should quantify the gain before the design lands.

Opt-in trigger use is a separate security/API decision. `DIRECTONLY` remains
the safe default.
