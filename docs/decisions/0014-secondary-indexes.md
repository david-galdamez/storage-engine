# 0014. Secondary indexes

- Status: proposed (Phase 8, step 0, 2026-12-04)
- Date: 2026-12-04

## Context

Until Phase 8, a query narrows only on `_id` (ADR 0012, planner). Every other
filter is a full scan of the model's B+Tree, parsing each document. Phase 8
adds secondary indexes: single-field, compound and unique, as CLAUDE.md
section 9 requires ("single-field, compound, unique, early on").

Five facts from earlier phases shape the design.

- The catalog keeps one descriptor per model in a B+Tree at page 1
  (ADR 0010). The descriptor is strict: an unknown key is `CorruptCatalog`.
  Adding a key is therefore a format change that old binaries must refuse,
  not silently ignore.
- The file header has no room for new fields without a version bump, and
  ADR 0010 (Q8) decided that a new catalog feature does not bump it.
- `Pager::atomic` calls nest: an inner call joins the outer operation, so one
  WAL record can cover several B+Trees. `drop_model` already relies on this.
- Object keys are sorted (ADR 0008), so a compound index spec is an array of
  field paths, not an object.
- The B+Tree key is bounded. `max_key_len` is 105 bytes at 512-byte pages and
  1001 bytes at the default 4 KiB page size (ADR 0005). An index key must fit
  in it, and the limit depends on the page size.

Indexes also need an order that agrees with the query layer. A range scan
over an index must return exactly the documents that `order::compare`
(ADR 0012, value order) puts inside the bounds. A byte order that differed
from `compare` on any pair would return wrong results without an error.

Finally, an index is a second copy of part of each document. Every write to
a model must update all of its indexes in the same atomic operation as the
document, or a crash can leave them disagreeing (ADR 0006).

## Options considered

### 1. Where index descriptors live

- **Separate catalog entries** keyed `.<model>.<index>`. Each index is its
  own catalog record. It needs a second lookup on every write and a
  naming rule that keeps index names out of the model namespace.
- **An `indexes` array inside the model descriptor.** One read gives the
  model and all its indexes. The descriptor is still one record, so
  `drop_model` removes everything at once.

**Chosen:** the `indexes` array inside the model descriptor, with entries
`{name, fields: [path...], unique: bool, root: int64}`. Limits: at most 16
indexes per model (`MAX_INDEXES`) and 8 fields per index
(`MAX_INDEX_FIELDS`). Index names follow the `ModelName` rules. Indexing
`_id` is forbidden, because the B+Tree already is the `_id` index. Entries
are read borrowed (`IndexRef<'b>`), like the schema in ADR 0011.

### 2. Format guard for old binaries

- **Bump the file header version** so old binaries refuse the file. This
  changes the header for every database, including those with no indexes.
- **No bump; rely on the strict descriptor parser.** A database with an
  index has an `indexes` key that an old binary refuses with
  `CorruptCatalog`. A database without indexes has no new key, so it stays
  readable by both.

**Chosen:** no bump. The same reasoning as ADR 0010 (Q8). Descriptors
without `indexes` still parse. The new key is the format guard.

### 3. Key encoding

- **Encode the value with the document format (ADR 0008).** The document
  bytes are not canonical (ADR 0008, consequences), so equal values can
  have different bytes. The order would not agree with `order::compare`.
  Rejected.
- **A new order-preserving encoding that agrees with `order::compare`
  exactly.** Each component is a bracket byte (`bracket()` + 1, values
  1..=9) followed by a payload:
  - `Null`: no payload.
  - Numbers (`Int64` and `Float64` share one encoding, so `1` and `1.0`
    are equal): the order-flipped `f64` rounded toward -∞ (8 bytes), then
    a `u16` big-endian delta with the exact integer remainder (below 2^11).
    `-0.0` is stored as `0`. `NaN` has its own sub-tag below all numbers.
  - `String` and `Binary`: each `0x00` byte is escaped as `00 FF`, and the
    value ends with `00 00`.
  - `Uuid`: the 16 raw bytes.
  - `Bool`: 1 byte.
  - `Datetime`: `i64` big-endian with the sign bit flipped.
  - `Object`: each entry is (escaped key, value), and the object ends with
    `0x00`.

  Every component is self-delimiting, so a compound key is the
  concatenation of its components. The `i64` to `f64` conversion rounds
  toward -∞ without `as` (high and low halves, `next_down` when the
  rounding went up), so it follows the project lint rules.
  Ascending order only. Reverse scans cover descending single fields.
  Per-field descending is a follow-up.

  **Chosen.**

- **Use a generic encoding (for example, a crate such as `memcomparable`).**
  A new dependency (ADR 0009 required one for the JSON parser) and an
  order that the project does not control. It would need its own check
  against `order::compare`. Rejected.

### 4. Entry layout

- **Unique indexes store `key = enc(fields)`, `value = _id`.** A unique
  check is a point lookup. Non-unique indexes would use a different layout.
  Two layouts mean two scan paths and two sets of tests.
- **Every index uses `key = enc(fields) ++ _id` (16 bytes), empty value.**
  Keys are unique even when the fields are equal, so one layout serves all
  indexes. The `_id` is always the tie-break.

**Chosen:** one layout. Unique check: seek to `enc`. If the next entry
starts with `enc` and has a different `_id`, the write fails with
`DuplicateKey`. A key longer than `max_key_len` fails with
`CatalogError::IndexKeyTooLarge`, and the whole operation is aborted.

### 5. Missing fields, null and arrays

- **Skip documents where the field is missing** (sparse). A query for
  `null` would then need a full scan, and the index would not answer the
  question it exists for.
- **Index a missing field as `null`.** Every document appears in every
  index, and an equality on `null` is answered by the index.
- **Unique indexes skip null or missing values** (MongoDB's sparse unique).
  This needs the sparse option, which is a follow-up.
- **Unique indexes count null or missing as a value**, like MongoDB without
  the sparse option. One document can lack the field, but a second document
  that also lacks it is a duplicate.
- **Multikey indexes** (an index entry per array element). This needs
  deduplication and a unique rule per element. It is out of scope.
- **Reject arrays along an indexed path** (`IndexedArray`), also during a
  backfill. The rule is simple and safe, so no index can silently miss an
  element.

**Chosen:** missing fields are indexed as `null`. Unique indexes count null
or missing as a value. An array along an indexed path is rejected
(`IndexedArray`). Multikey, sparse and partial indexes are follow-ups.

### 6. Atomicity of a write

- **Write the document, then update the indexes**, in separate operations.
  A crash between them leaves an index that disagrees with the model.
- **Document write and all index updates in one `write_model` atomic
  operation.** The result is one WAL record (ADR 0006), so recovery
  restores both or neither.

**Chosen:** one atomic operation. `delete` moves under `write_model`, too.
`Database::delete` is not wrapped in it today, so it must be changed. When
the old and new keys of an index are identical, that index is not written.
Two reusable buffers hold the old key and the new key.

### 7. Building an index on existing data

- **Build in chunks**, with a resumable state. This needs a state record
  and a recovery rule for it.
- **Backfill in one atomic operation.** Create the tree, then run a re-seek
  loop over the model tree (ADR 0013 style). A uniqueness or array
  violation aborts everything. The page count and the WAL end are then
  unchanged.

**Chosen:** one atomic operation. The whole index is one WAL record. This
has the same size limit as `drop_model`, about 4 GiB. Chunked backfill is a
follow-up.

### 8. Planner

- **Use any index for any filter.** Needs a cost model and a choice among
  many plans. Out of scope.
- **A fixed, ordered set of rules.** Only top-level `AND` keys count, and
  only scalar, non-array literals with `$eq`, `$gt`, `$gte`, `$lt` and
  `$lte`. An equality on a field is a prefix. A range on the next field
  becomes bounds inside the literal's type bracket. `$gte: null` is treated
  as `$eq: null`. The choice order is:
  1. `_id` equality;
  2. a unique index with an equality on all its fields;
  3. the longest equality prefix, then an index with a range;
  4. on a tie, the first index in descriptor order;
  5. an `_id` range;
  6. a full scan.

  `$in`, `$or`, `$ne`, `$exists`, `$type`, and object or array literals do
  not use an index. Those are follow-ups. The whole filter is still checked
  on every candidate document.

**Chosen:** the fixed rules. `Plan<'k>` gains
`IndexScan { index: &str, lower: Bound<&'k [u8]>, upper: Bound<&'k [u8]> }`.
The bounds borrow a key buffer that the caller owns. Results of an index
plan come in index order. This is documented in `FindOptions` and shown in
`explain`.

### 9. Writes that use an index

- **`delete_many`** may use any index plan. Each step re-seeks from
  `Excluded(last index key)`, so a deleted entry is never revisited.
- **`update_*` with an index plan** can see a document twice: an update
  moves it to a later key in the same index. This is the Halloween problem.
  - Use an index plan only when no update path overlaps the index fields
    (`path::overlaps`).
  - Otherwise use the `_id` plan, or a full scan.

**Chosen:** the rules above. The `_id` scan is already safe (ADR 0013,
option 6).

### 10. Read API

- **Keep `find` and `count` on the `Database` and open each index cursor
  inside them.** The planner would then run without the indexes in hand.
- **A new `Database::read_model(&self, model, |&Pager, ModelRef|)`,** the
  read-side twin of `write_model`. `find` and `count` plan with the indexes
  in hand. The index cursor and the document lookup both borrow `&Pager`.

**Chosen:** `read_model`.

### 11. Unique checks in a multi-document update

- **Check uniqueness once, at the end of the update.** The result is less
  work, but a partial state would be visible while the update runs.
- **Check after each document**, as MongoDB does. A swap of two unique
  values inside one `update_many` can then fail, even though the final
  state would be valid.

**Chosen:** check after each document. The swap case is a documented
consequence.

### 12. Verification

- **Keep `verify` as it is.** Indexes could then be corrupt without a
  report.
- **Add the index trees to `verify_file`.** Checks: the entry count equals
  the document count, each document's key is present, and uniqueness holds.

**Chosen:** add the index trees to `verify_file`.

## Decision

- Index descriptors are an `indexes` array inside the model descriptor
  (option 1). Limits: 16 indexes per model, 8 fields per index. Indexing
  `_id` is forbidden.
- No file header version bump (option 2). Old descriptors still parse.
- Key encoding as in option 3. It agrees exactly with `order::compare`.
  Ascending only.
- Every index key is `enc(fields) ++ _id`, with an empty value (option 4).
- Missing fields are indexed as `null`. Unique indexes count null or
  missing as a value. Arrays along an indexed path are rejected (option 5).
- Document write and index updates share one atomic operation (option 6).
- Backfill on `create_index` is one atomic operation (option 7).
- The planner follows the fixed rules and choice order of option 8.
- `delete_many` may use any index plan. `update_*` uses an index plan only
  when no update path overlaps the index fields (option 9).
- `Database::read_model` is the read-side entry point (option 10).
- Unique checks run after each document of a multi-document update
  (option 11).
- `verify_file` covers index trees (option 12).
- No new dependencies, no `unsafe`, and no change to the pager, the WAL, the
  node format, the document format or the `StorageEngine` trait.

## Consequences

- Index keys are bounded by `max_key_len`, which depends on the page size:
  105 bytes at 512-byte pages and 1001 bytes at 4 KiB. A longer key fails
  the write with `IndexKeyTooLarge`, and the whole operation is aborted.
- Each write costs one extra B+Tree insert or delete per index whose key
  changed. An unchanged index is not written.
- Creating an index on a large model is one WAL record, with the same
  roughly 4 GiB limit as `drop_model`.
- Unique checks in a multi-document update can fail on a swap of values
  inside the same update (option 11).
- Results of an index plan come in index order, which is not the order of
  the model tree. This is documented.
- Range bounds on a field are inside the literal's type bracket, so a
  `$gt: 5` never returns strings. This matches the value order of ADR 0012.
- Old binaries refuse a database that has indexes (`CorruptCatalog`), and
  they read a database without indexes unchanged.
- The model descriptor grows with each index. With the limits above the
  descriptor stays small, but it is still one catalog record.
- Multikey, sparse, partial, descending fields, `$in` and `$or` index plans,
  sort on an index, cost-based plan choice, covered queries, chunked
  backfill and collation are out of scope (see the Phase 8 roadmap).
