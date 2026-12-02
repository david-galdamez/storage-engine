# Phase 7: Query engine (filters, projections, partial updates)

Goal: query a model with MongoDB-style JSON filters, shape the results with
projections, and change documents with partial updates instead of full
replaces. A filter, a projection and an update are each JSON text. They are
parsed into a Phase 5 document (ADR 0008) and then walked as borrowed views
(`ObjectRef<'f>`), like the validation schema in ADR 0011. Nothing is compiled
into an owned tree.

Execution scans the model's B+Tree with the existing cursor. A small planner
turns an `_id` equality into a point lookup and an `_id` range into a bounded
range scan. Phase 8 adds index plans to the same `Plan` enum.

The phase has two parts, each on its own branch and merged on its own:

- Phase 7a, the read path (`feat/query-read`): value order, extended JSON
  input, field paths, filters, projections, `find`, `count`, `explain`.
- Phase 7b, the write path (`feat/query-write`): `$set`, `$unset`, `$inc`,
  `update_one`, `update_many`, `delete_many`.

The new layer `src/query/` sits above `catalog`. The pager file format, the
WAL format, the node format, the document format and the `StorageEngine`
trait do not change. The document layer gains a value order
(`src/document/order.rs`), an extended JSON input mode and
`DocumentBuilder::value`. Phase 7b gives the catalog two `pub(crate)` hooks.

Related decisions:

- [ADR 0012](../decisions/0012-query-language.md) (query language): filter
  language, value order, array and null rules, projections, planner, executor.
- ADR 0013 (partial updates, `docs/decisions/0013-partial-updates.md`):
  update operators, rebuild-on-write, atomicity, re-seek loop. Written at the
  start of 7b.
- [Amendment 1 to ADR 0009](../decisions/0009-json-serde.md): extended JSON
  input (`$uuid`, `$date`, `$binary`, `$float`) as an opt-in mode, used by
  filters, projections, updates and the REPL `insert`/`replace`.
- It closes two open notes in [ADR 0008](../decisions/0008-document-format.md):
  value equality (the `Value` doc in `reader.rs`) and array fan-out (the
  `get_path` doc).

Out of scope:

- Aggregations (`$match`, `$group`, `$sort`, `$project` stages): Phase 10, as
  the README roadmap already says. They need sort and group buffers (owned
  data, memory limits, spill to disk) and gain from Phase 8 indexes.
- Sort by any field other than `_id` (Phase 8 index order, Phase 10 `$sort`).
  `_id` order, forward or reverse, is free and included.
- Secondary indexes and index plans (Phase 8). `$in` on `_id` as several point
  lookups (Phase 8 planner).
- `$regex`, `$all`, `$elemMatch`, `$size`, `$mod`, `$expr`, `$where`, `$text`,
  geo and bitwise operators, `$comment`, `$jsonSchema` inside a filter.
- Positional updates (`$`, `$[]`, `$[<id>]`) and array update operators
  (`$push`, `$pull`, `$addToSet`, `$pop`).
- `$min`, `$max`, `$mul`, `$rename`, `$currentDate`, `$setOnInsert`, upserts.
- Update paths that go through an array, including array padding.
- Projection operators (`$slice`, `$elemMatch`, `$`) and computed fields.
- Collation: strings compare by UTF-8 bytes.
- Cursors kept across calls (`getMore`), transactions or isolation across
  commands (Phase 9).
- The wire protocol (Phase 11).
- A filter cache, and a compiled or owned filter AST.
- Any change to the file header, the WAL, the node format or the engine trait.

Reading (_Database Internals_):

- Ch. 1, DBMS Architecture (query processor, query optimizer, execution
  engine).
- Ch. 1, Data Files and Index Files (index-organized tables: the `_id` tree is
  the primary index).
- Ch. 2, B-Tree Basics (lookups and range scans).
- Ch. 4, sections on leaf links and range scans.
- Ch. 5, Transaction Processing and Recovery (Buffer Management, Recovery, Log
  Semantics) for 7b.

Extra (the book covers storage more than query processing):

- Hellerstein, Stonebraker and Hamilton, _Architecture of a Database System_,
  section 4.
- Graefe, "Volcano: An Extensible and Parallel Query Evaluation System".
- MongoDB manual: Query and Projection Operators, Comparison/Sort Order, Query
  an Array, Query for Null or Missing Fields, Update Operators.

Section names were cited from memory. Check them against the book.

## Decisions approved by the owner (2026-12-01)

1. Split into 7a (read, `feat/query-read`) and 7b (write, `feat/query-write`),
   two PRs.
2. Aggregations stay in Phase 10 (README roadmap). CLAUDE.md section 9
   "aggregations in scope" means the project.
3. Sort by field deferred to Phase 8/10. `_id` order (forward/reverse)
   included.
4. Evaluation: borrowed walk of the validated filter document. No owned AST.
5. NaN is the smallest number in range comparisons (consistent with the total
   order).
6. Extended JSON input is used for filters, projections, updates AND for REPL
   `insert` and `replace` (`src/cmd/repl.rs`, the two `json::parse_into`
   calls). The catalog descriptor/schema parse (`src/catalog/descriptor.rs`)
   stays `Plain`. So `scan` output can be inserted again. This REPL change
   belongs to step 9.
7. `update_many`/`delete_many`/`update_one`: one `Pager::atomic` for the whole
   operation (all or nothing).
8. No-op updates are not written; the result reports `matched` and `modified`.
9. Limits accepted: `MAX_FILTER_CLAUSES` 512, `MAX_IN_LEN` 10_000,
   `MAX_PROJECTION_PATHS` 256, `MAX_UPDATE_PATHS` 256, `MAX_PATH_SEGMENTS` =
   `MAX_DEPTH` (100).
10. REPL: keep `find <model> <id>`, add `query <model> <filter> ...`.
11. `$type` accepts only the ten ADR 0008 names (no "number" alias).
12. Update paths through arrays are rejected in Phase 7 (`InvalidUpdate`).
13. API: free functions in `query::exec` taking `&Database` / `&mut Database`.

## Design constraints

### Filters

Filter language:

```
filter    := { clause, ... }                  (clauses are ANDed; {} matches all)
clause    := path: literal                    (shorthand for {"$eq": literal})
           | path: { op: arg, ... }           (every key starts with '$')
           | "$and" | "$or" | "$nor": [filter, ...]   (non-empty)
op        := $eq | $ne | $gt | $gte | $lt | $lte   (arg: any value)
           | $in | $nin                        (arg: array)
           | $exists                           (arg: bool)
           | $type                             (arg: type name or non-empty list of names)
           | $not                              (arg: an operator object, not a literal)
path      := dotted field path ("a.b.2.c")
```

- An operator object is a value object with at least one key, and all of its
  keys start with `$`. A value object with no `$` key, including the empty
  object `{}`, is a literal. So `{"a": {"b": 1}}` and `{"a": {}}` are equality
  with an embedded document. Mixing `$` keys and plain keys in one value object is an
  error.
- `$not` is per field, as in MongoDB. Top-level negation is `$nor`.
- Type names are the ten names of ADR 0008, shared with ADR 0011 through
  `document::TYPE_NAMES`. No "number" alias.

Filter as a borrowed document:

- `query::parse_json(text, &mut Vec<u8>)` parses with extended JSON input into
  a caller buffer.
- `Filter::new(ObjectRef<'f>)` checks the whole grammar once and keeps the
  borrowed root. `Filter::matches(&self, ObjectRef<'_>) -> bool` walks the
  filter and the document together. It never fails and never allocates.
- Validate eagerly, read without errors afterwards (same idea as
  `DocumentRef::parse`, ADR 0008 section 7, and `check_schema` + `validate`,
  ADR 0011).
- Operators are dispatched by string compare on each evaluation. A compiled
  flat form is a possible follow-up with its own owned-data ADR.
- Key order inside a filter, projection or update does not matter (sorted
  keys, ADR 0008 section 2).
- A duplicate key in filter JSON is `DocumentError::DuplicateKey` (MongoDB
  keeps the last one).

Paths and arrays: `visit_path(root, path, f)` resolves a path and calls
`f(Some(value))` for each value reached, or `f(None)` for each branch where the
path is missing. `f` returns `ControlFlow`.

- On an object, a segment is a key.
- On an array, a segment of only digits is an index. Any other segment fans out
  over the elements that are objects. One level deep: nested arrays are not
  entered, as in MongoDB.
- A scalar in the middle of the path is a missing branch.
- At a fan-out point, an array element that is not an object gives a missing
  branch: `f(None)` is called for it. An empty array gives no branch at all.
  So `{"a.b": null}` matches `{"a": [1]}` but not `{"a": []}`.
- The step 6 table tests are the specification for these corner cases. MongoDB
  parity is not promised for them.
- Every subtree is visited at most once per path: O(document size).

Array semantics:

- `$eq`, `$gt`, `$gte`, `$lt`, `$lte`, `$in` match when the value at the path,
  or any of its elements one level down when it is an array, satisfies it. So
  `{"tags": "x"}` matches `["x", "y"]`, and `{"tags": ["x", "y"]}` matches the
  whole array.
- `$ne`, `$nin`, `$not` are the negation of the positive form ("no element
  matches").
- `$type` checks the value and the elements of an array value.
- `$exists: true` matches if any branch reaches a value. `$exists: false` is
  its exact negation: it matches when no branch reaches a value.

Null and missing:

- `{"a": null}`, `$eq: null`, `$in: [..., null, ...]` also match when the field
  is missing on some branch.
- `{"a": {"$ne": null}}` therefore means "present and not null".
- `$gte: null` and `$lte: null` behave like `$eq: null`. `$gt: null` and
  `$lt: null` match nothing.

### Value order and comparison

One total order, `document::order::compare(Value, Value) -> Ordering`, with
BSON-like type brackets:

```
Null < Numbers (int64, float64) < String < Object < Array < Binary < Uuid < Bool < Datetime
```

- Uuid takes the place of BSON's ObjectId.
- Numbers compare by exact value across int64 and float64 (`cmp_i64_f64`), no
  `as`, no rounding: bit decomposition plus `trunc`. -0.0 equals 0. NaN equals
  NaN and is below every other number (owner decision 5).
- Strings: UTF-8 bytes (code point order).
- Objects: entries in stored (sorted) key order: key bytes, then value, then
  count. Equality ignores insertion order.
- Arrays: element by element, then length.
- Binary and Uuid: memcmp (Uuid = v7 time order). Bool false < true. Datetime
  as i64.

Operators:

- `$eq`, `$in` use `compare == Equal`, so `{"n": 1}` matches `1.0`.
- `$gt`, `$gte`, `$lt`, `$lte` only match values in the literal's bracket (type
  bracketing).
- The total order is still needed for `_id` ranges, future sort, and Phase 8
  index key encoding (which must agree with it).

Rejected: erroring on cross-type comparison (one bad document fails the query);
byte compare (bytes are not canonical).

### Projections

```
{ path: 1|0|true|false, ... }   inclusion or exclusion, never both
```

- Only mix allowed: `"_id": 0` in an inclusion projection. `_id` included by
  default. `{}` returns the whole document.
- Dotted inclusion keeps parent objects and only the named leaves; applies to
  object elements of arrays and drops other elements, as in MongoDB.
- In a projection path, a digits-only segment is never an array index. It is
  matched as an object key. Projection paths through arrays fan out over the
  object elements only (MongoDB behavior).
- Path collisions (`a` with `a.b`) are errors.
- Output goes into a caller-owned `Vec<u8>` through `DocumentBuilder`, so the
  result is a document. Writing JSON straight from the view was rejected (ties
  projection to JSON).
- Subtrees are copied with the new `DocumentBuilder::value(Value<'_>)`
  (recursive, keeps size/depth checks). Verbatim container copy is a
  performance follow-up.

### Extended JSON input (ADR 0009, amendment 1)

- `json::parse_into_mode(input, b, JsonMode::Extended)`.
- An object whose first key is `$uuid`, `$date`, `$binary` or `$float` must
  have exactly that one key. `$uuid`: 8-4-4-4-12 hex string. `$date`: i64
  milliseconds. `$binary`: hex (either case). `$float`: "NaN", "Infinity",
  "-Infinity".
- Any other `$` key stays an ordinary key.
- Still streaming: the visitor looks at the first key before calling
  `begin_object`; no owned string.
- `JsonMode::Plain` (current `parse_into`) is unchanged.
- Used by filters, projections, updates, and the REPL `insert` and `replace`
  (owner decision 6). The catalog schema parse stays Plain.

### Partial updates (7b)

```
update := { "$set"?: {path: value, ...}, "$unset"?: {path: any, ...}, "$inc"?: {path: number, ...} }
```

- At least one operator and nothing but operators (replacement-style is
  `replace`).
- Every path valid; no path is a prefix of another or appears twice, across all
  operators.
- A path touching `_id` (`_id` or `_id.x`) is `ImmutableId`.
- Update paths only go through objects. Through an array: `InvalidUpdate`
  (owner decision 12).
- `$set` creates missing parent objects. A scalar on the way is `TypeMismatch`.
  `$unset` of a missing path is a no-op.
- `$inc` needs a numeric or missing target (created with the increment).
  int64+int64 uses `checked_add` (`Overflow`). Any float gives float64 via
  `i64_to_f64` (round once, hi/lo `mul_add` trick as `json::u64_to_f64`).
- Apply: decode, rebuild, re-encode. `Update::apply(doc, out)` merges sorted
  fields with update paths level by level into a new `DocumentBuilder`. Reports
  `changed`; same type and same value counts as no change. Unchanged documents
  are not written (owner decision 8).
- New bytes go through the same checks as `put_document`: parse,
  `doc.id() == Some(id)`, schema `validate` (ADR 0011). Failure aborts.
- Atomicity: `update_many`, `update_one`, `delete_many` are each one
  `Pager::atomic`, all or nothing (owner decision 7).

### Execution

```rust
enum Plan {
    IdLookup(Uuid),
    IdRange { lower: Bound<Uuid>, upper: Bound<Uuid> },
    CollectionScan,
}
```

- `IdLookup` from a top-level `"_id": <uuid>` or `"_id": {"$eq": <uuid>}`.
  `IdRange` from top-level `_id` `$gt/$gte/$lt/$lte` with uuid literals.
  Everything else is `CollectionScan`. The plan only narrows keys; the whole
  filter is evaluated on every candidate. Phase 8 adds `IndexScan`.
- Several top-level `_id` operators are intersected. The tightest lower bound
  and the tightest upper bound are kept; on a tie, `Excluded` beats `Included`.
  `_id` `$eq` with any range operators gives `IdLookup`, and the residual filter
  still checks the bounds.
- Only uuid literals take part. A non-uuid `_id` literal anywhere at the top
  level makes the plan `CollectionScan`.
- An empty interval is allowed. The scan then returns nothing.
- Push executor: the B+Tree cursor is a lending cursor (ADR 0005 option 7), so a
  pull `Iterator` of documents is impossible without copying. `find` calls
  `f(DocumentRef<'_>) -> Result<ControlFlow<()>, QueryError>`. `limit` and the
  callback stop the scan early. `skip`/`limit` count matched documents.
  `Direction::Reverse` gives `_id` descending. `count` with `{}` reads no values
  (`next_entry(None)`), so no overflow pages.
- 7a uses only public `Database::find` and `Database::scan`. No catalog change
  in 7a.
- 7b write loop, inside one `atomic`: open cursor from `Excluded(last_id)` (or
  the plan's lower bound first); scan to a match; copy its 16-byte key to a stack
  array and bytes into a reused buffer; drop the cursor; write or delete; reopen
  after that key. Cost O(matches × log n) extra descents. No id list. `_id`
  never changes, so no Halloween problem on the primary tree (Phase 8 index
  scans must handle it).

### Errors

One `thiserror` enum `QueryError`:

- `InvalidFilter { path: String, reason: &'static str }`
- `InvalidProjection { path, reason }`
- `InvalidUpdate { path, reason }`
- `ImmutableId`
- `TypeMismatch { path, reason }`
- `Overflow { path: String }`
- `Catalog(#[from] CatalogError)`
- `Document(#[from] DocumentError)`
- `Engine(#[from] BTreeError)`
- `Pager(#[from] PagerError)`

Path strings are built only on failure (ADR 0011 option 3, extended by ADR
0012). Errors never hold document values.

### Limits (constants in `src/query/mod.rs`)

| Constant | Value | Bounds |
|---|---|---|
| `MAX_PATH_SEGMENTS` | `MAX_DEPTH` (100) | a deeper path can never match |
| `MAX_FILTER_CLAUSES` | 512 | operators plus logical branches, counted by `Filter::new` |
| `MAX_IN_LEN` | 10_000 | elements of `$in`/`$nin` |
| `MAX_PROJECTION_PATHS` | 256 | projection paths |
| `MAX_UPDATE_PATHS` | 256 | update paths (O(n²) conflict check) |

Filter nesting is bounded by `MAX_DEPTH`, which bounds evaluator recursion.

### Other

- No new dependency (REPL splits JSON values with `serde::de::IgnoredAny`).
- No `unsafe`, no `#[allow]`, no `#[expect]`.
- Owned data, in full: caller-owned document buffers (filter, projection,
  update, output; ADR 0008 section 8 pattern); the reused cursor value buffer
  (ADR 0005 option 7); error path `String`s (ADR 0012). No id lists, no sort
  buffers.

## Steps, Phase 7a: read path (`feat/query-read`)

| # | Step | Goal | Reading | Status |
|---|---|---|---|---|
| 0 | ADRs and roadmap | ADR 0012 (proposed), ADR 0009 amendment 1 (proposed), this file, README row 7 | Ch. 1 DBMS Architecture | Done |
| 1 | Value order | `document/order.rs`, `Value::type_name`, `TYPE_NAMES` moved | Ch. 3 Primitive Types | Done |
| 2 | Extended JSON input | `JsonMode::Extended` in `document/json.rs` | Ch. 3 Binary Encoding | Done |
| 3 | Builder copy | `DocumentBuilder::value` | — | Done |
| 4 | Query skeleton and paths | `query/{mod,error,path}.rs`, `visit_path` with fan-out | — | Done |
| 5 | Filter check | `query/filter.rs`: `Filter::new` | Ch. 1 Query processor | Done |
| 6 | Filter evaluation | `Filter::matches` | — | Done |
| 7 | Projection | `query/projection.rs` | — | Done |
| 8 | Planner and executor | `query/{plan,exec}.rs`: `plan`, `find`, `count` | Ch. 1 Data Files and Index Files; Ch. 2 B-Tree Basics | Done |
| 9 | REPL | `query`, `count`, `explain`; `insert`/`replace` use Extended JSON | — | Done |
| 10 | Docs | ADRs accepted, README, AGENTS.md section 9 | — | Done |

### Step 0: ADRs and roadmap

- Files: `docs/decisions/0012-query-language.md` (proposed); amendment 1 in
  `docs/decisions/0009-json-serde.md` (proposed); this file; README roadmap
  row 7 ("In progress"); a note in ADR 0008 that the Phase 7 value-order and
  fan-out notes are resolved by ADR 0012.
- Commit: `docs: add ADR 0012, ADR 0009 amendment and phase 7 roadmap`

### Step 1: Value order

- `src/document/order.rs` (new):

  ```rust
  pub fn compare(a: Value<'_>, b: Value<'_>) -> Ordering
  pub const fn bracket(v: &Value<'_>) -> u8
  pub fn same_value(a: Value<'_>, b: Value<'_>) -> bool  // same type tag and compare == Equal
  pub(crate) fn cmp_i64_f64(i: i64, f: f64) -> Ordering
  pub(crate) fn i64_to_f64(i: i64) -> f64  // round to nearest even, hi/lo mul_add
  ```

  `json::u64_to_f64` moves here as `pub(crate)`.
- `src/document/reader.rs`: `impl Value { pub const fn type_name(&self) -> &'static str }`.
- `src/document/mod.rs`: `pub const TYPE_NAMES: [&str; 10]`, `pub mod order;`.
- `src/catalog/schema.rs`: use `Value::type_name` and `document::TYPE_NAMES`;
  delete private copies. No behavior change.
- `compare` recursion bounded by `MAX_DEPTH`.
- Tests `tests/document_order.rs`:
  - bracket order table (all pairs);
  - numeric edge cases: 2^53 vs 2^53+1 vs 9007199254740992.0, i64::MAX vs
    9.223372036854775807e18, i64::MIN vs -9.223372036854775808e18, 0.5 vs 0 and
    1, -0.0 == 0, NaN == NaN, NaN < i64::MIN, ±Infinity;
  - object order ignores insertion order;
  - proptest over `tests/support/doc_model.rs` values: reflexive, antisymmetric,
    transitive, `same_value` implies Equal;
  - proptest `cmp_i64_f64` agrees with float compare for |i| ≤ 2^53 and is
    monotone in i;
  - `i64_to_f64` agrees with `i.to_string().parse::<f64>()`.
- Commit: `feat(document): add total value order across the ten types`

### Step 2: Extended JSON input

- `src/document/json.rs`: `pub enum JsonMode { Plain, Extended }`,
  `pub fn parse_into_mode(input: &str, b: &mut DocumentBuilder<'_>, mode: JsonMode) -> Result<(), DocumentError>`.
  `parse_into` calls it with Plain. In Extended, `ValueSeed::visit_map` reads the
  first key with a seed returning a marker for the four forms or calling
  `begin_object` + `key(s)`. After a marker, the value is type-checked and the
  map must be empty. New `DocumentError::Extended(&'static str)`. Root object is
  never an extended form.
- Tests `tests/document_json.rs`:
  - each form;
  - errors: `{"$uuid":5}`, bad uuid, `{"$uuid":"..","a":1}`, `{"$date":1.5}`,
    odd or non-hex `$binary`, `{"$float":"x"}`, `{"$float":1.0}`;
  - `{"$foo":1}` stays an object; Plain leaves `{"$date":1}` an object;
  - proptest round trip doc_model → Display → Extended parse gives `same`;
  - no panic on random text in either mode.
- Commit: `feat(document): add extended JSON input mode`

### Step 3: Builder copy

- `src/document/builder.rs`: `pub fn value(&mut self, v: Value<'_>) -> Result<(), DocumentError>`
  (recursive via `begin_*`/`end`, keeps limits).
- Tests `tests/document_builder.rs`: proptest copy round trip; `TooDeep` for a
  99-deep value under depth 2; `TooLarge`.
- Commit: `feat(document): add DocumentBuilder::value to copy a borrowed value`

### Step 4: Query skeleton and paths

- `src/query/mod.rs`: docs, limit constants,
  `parse_json(text: &str, out: &mut Vec<u8>) -> Result<(), QueryError>` (clears
  out, Extended, finish).
- `src/query/error.rs`: `QueryError`.
- `src/query/path.rs`:

  ```rust
  pub struct FieldPath<'a>(&'a str);
  impl<'a> FieldPath<'a> {
      pub fn parse(s: &'a str) -> Result<Self, &'static str>  // non-empty segments, no segment starting with '$', ≤ MAX_PATH_SEGMENTS
      pub fn segments(&self) -> std::str::Split<'a, char>
  }
  pub fn visit_path<'d>(root: ObjectRef<'d>, path: FieldPath<'_>, f: &mut impl FnMut(Option<Value<'d>>) -> ControlFlow<()>) -> ControlFlow<()>
  ```

- `src/lib.rs`: `pub mod query;`
- Tests (unit + `tests/query_path.rs`):
  - nested objects, array of objects fan-out, array of scalars at leaf, numeric
    index, numeric key on an object, scalar mid-path (None), nested arrays not
    entered, early Break;
  - proptest: without arrays, exactly one item equal to `ObjectRef::get_path`;
  - parse rejections `""`, `"a..b"`, `"a."`, `"$a"`, 101 segments.
- Commit: `feat(query): add query layer skeleton and field path visitor`

### Step 5: Filter check

- `src/query/filter.rs`: `pub struct Filter<'f> { root: ObjectRef<'f> }`,
  `new(root) -> Result<Self, QueryError>`, `const fn root()`. Checks every
  grammar rule and counts clauses. The error path is the filter location
  (`$or.1.age.$gt`), built with a stack `Trail` like `schema.rs`.
- Tests `tests/query_filter_check.rs`:
  - one per rejection: unknown op; `$and`/`$or`/`$nor` not an array, empty, or
    not objects; `$in` not an array or longer than `MAX_IN_LEN`; `$exists` not
    a bool; `$type` unknown name or empty list; `$not` with a literal or an
    empty object; mixed keys; bad path; more than `MAX_FILTER_CLAUSES`;
  - error path text;
  - all valid forms accepted;
  - proptest: no panic.
- Commit: `feat(query): add filter grammar check`

### Step 6: Filter evaluation

- `filter.rs`: `pub fn matches(&self, doc: ObjectRef<'_>) -> bool` using
  `visit_path` and `order::compare`, with the array, null and bracket rules. No
  allocation.
- Tests `tests/query_filter.rs`, table driven (about 80 rows: doc JSON, filter
  JSON, expected):
  - every operator, bracketing, int vs float;
  - arrays (element, whole array, `$ne`), nested through arrays of objects;
  - null vs missing, `$exists` with fan-out, `$type` on arrays;
  - `$not`, `$and`, `$or`, `$nor`;
  - `_id` with `$uuid`, `$date` literals.
  Proptest: `{}` matches all; `$nor: [f]` equals `!f`; `$or` and `$and` laws;
  `{x: v}` matches and `{x: {$ne: v}}` does not; `$not $gt` is the complement of
  `$gt`; no panic.
- Commit: `feat(query): evaluate filters against borrowed documents`

### Step 7: Projection

- `src/query/projection.rs`: `pub struct Projection<'p> { root, mode: Mode, include_id: bool }`,
  `new(root) -> Result<Self, QueryError>`,
  `apply(&self, doc: ObjectRef<'_>, out: &mut Vec<u8>) -> Result<usize, QueryError>`
  (clears out). Walks sorted fields with a prefix `Trail`; per field "whole",
  "partial (recurse)" or "skip": O(fields × paths).
- Tests `tests/query_projection.rs`: inclusion, exclusion, default `_id`,
  `_id: 0`, dotted into objects and arrays of objects, true/false and 1/0,
  mixing error, collision error, `{}` identity. Proptest: exclusion of a missing
  field is `same`; output parses; output keys are a subset of input keys.
- Commit: `feat(query): add inclusion and exclusion projections`

### Step 8: Planner and executor

- `src/query/plan.rs`: `pub enum Plan`, `pub fn plan(filter: &Filter<'_>) -> Plan`,
  `impl Display for Plan`.
- `src/query/exec.rs`:

  ```rust
  #[derive(Debug, Clone, Copy)]
  pub struct FindOptions<'q> { pub projection: Option<&'q Projection<'q>>, pub skip: u64, pub limit: Option<u64>, pub direction: Direction }
  impl Default for FindOptions<'_> { /* None, 0, None, Forward */ }
  pub fn find(db: &Database, model: &str, filter: &Filter<'_>, options: FindOptions<'_>, f: impl FnMut(DocumentRef<'_>) -> Result<ControlFlow<()>, QueryError>) -> Result<u64, QueryError>
  pub fn count(db: &Database, model: &str, filter: &Filter<'_>) -> Result<u64, QueryError>
  ```

  `Database::find` for `IdLookup`, `Database::scan` with plan bounds otherwise.
  `DocumentRef::parse` per value; a corrupt document is an error. Counters use
  `saturating_add`.
- `Direction` is the existing `crate::storage::engine::Direction`
  (`src/storage/engine.rs:20`). It is not a new type.
- Tests `tests/query_find.rs`:
  - planner table: `_id` equality, `$eq`, `$gte` + `$lt`, non-uuid literal
    gives a scan, `_id` in `$or` gives a scan, extra fields with `_id` give a
    lookup plus a residual filter;
  - proptest: find equals brute-force scan plus `matches`, in all directions;
  - skip and limit match a slice; Break stops the scan;
  - `IdLookup` on a missing id gives 0;
  - `count({})` equals the scan length with overflow documents at 512-byte
    pages;
  - `ModelNotFound`; projection through find.
- Commit: `feat(query): add _id planner, find and count`

### Step 9: REPL

- `src/cmd/commands.rs`, `src/cmd/repl.rs`: `query <model> [<filter>] [<projection>] [skip N] [limit N] [reverse]`
  (one doc per line); `count <model> [<filter>]`; `explain <model> <filter>`.
  The raw helper splits up to two JSON values with
  `serde_json::Deserializer::from_str(..).into_iter::<IgnoredAny>()` and
  `byte_offset()`. The rest is shlex words. `ReplError::Query(#[from] QueryError)`.
- `insert` and `replace` switch to `JsonMode::Extended` (owner decision 6), so
  `scan` and `query` output can be inserted again.
- Tests: unit tests in `repl.rs` (raw JSON with spaces, filter plus projection,
  limit and skip, count, explain on `{"_id":{"$uuid":".."}}`, invalid filter
  message, insert with `$date` stores a datetime); `tests/repl.rs`: restart,
  then `query` finds persisted documents.
- Commit: `feat(repl): add query, count and explain commands`

### Step 10: Docs

- ADR 0012 and ADR 0009 amendment 1 accepted; statuses and known limits here;
  README (status, Queries section with operators and examples, REPL commands,
  row 7a); AGENTS.md section 9 rows "Query language" and "JSON input".
- Commit: `docs: close phase 7a query read path in roadmap, README and ADRs`

## Steps, Phase 7b: write path (`feat/query-write`)

| # | Step | Goal | Reading | Status |
|---|---|---|---|---|
| 11 | ADR and roadmap | ADR 0013 (proposed), 7b section of this file | Ch. 5 Log Semantics | Planned |
| 12 | Update check | `query/update.rs`: `Update::new` | — | Planned |
| 13 | Update apply | `Update::apply` (rebuild) | Ch. 3 Binary Encoding | Planned |
| 14 | Write hook and delete-many | `Database::write_model`, `check_document`, `delete_many` | Ch. 4 Propagating Splits and Merges; Ch. 5 Buffer Management | Planned |
| 15 | Update many and one | `update_many`, `update_one` | Ch. 5 Recovery | Planned |
| 16 | Crash test | `tests/query_crash.rs` | Ch. 5 Recovery; ARIES | Planned |
| 17 | REPL | `update`, `update-one`, `delete-many` | — | Planned |
| 18 | Docs | ADR 0013 accepted, README, AGENTS.md section 9 | — | Planned |

Summary of steps 12 to 18. Details are expanded in step 11 when 7b starts.

- Step 12, `Update::new` rules as listed under Partial updates.
- Step 13: `pub struct Applied { pub changed: bool, pub len: usize }`,
  `apply(&self, doc, out) -> Result<Applied, QueryError>`.
- Step 14: `pub(crate) struct ModelRef<'b> { pub tree: BTree, pub schema: Option<ObjectRef<'b>> }`,
  `pub(crate) fn write_model<R, E>(&mut self, model: &str, f: impl FnOnce(&mut Pager, ModelRef<'_>) -> Result<R, E>) -> Result<R, E> where E: From<CatalogError> + From<PagerError>`,
  `pub(crate) fn check_document(schema, id, doc) -> Result<(), CatalogError>`,
  `put_document` refactored onto it, and
  `delete_many(db: &mut Database, model, filter) -> Result<u64, QueryError>`.
- Step 15: `pub struct UpdateResult { pub matched: u64, pub modified: u64 }`,
  `update_many`, `update_one` (first match in `_id` order).
- Step 16: crash test that cuts the WAL at each record end, at end plus 1, and
  mid-record.
- Step 17: REPL `update` (prints `matched=N modified=M`), `update-one`,
  `delete-many` (prints `deleted=N`), plus a SIGKILL test.
- Step 18: docs close Phase 7.

## Known limits and follow-ups (expected)

- Every candidate document is parsed eagerly before filtering (main performance
  debt, revisit with Phase 9).
- Full scan for anything that is not an `_id` predicate until Phase 8.
- No sort by field (Phase 8 and 10).
- Filter re-dispatched by operator string per document; no compiled plan.
- An update or delete of many documents is one WAL record: memory is about the
  pages changed; more than about 4 GiB fails (`RecordTooLarge`), as with drop.
- Each matched write costs one re-descent.
- Object equality ignores key order (differs from MongoDB).
- NaN is the smallest number in range comparisons (differs from MongoDB in
  corner cases).
- `$`-prefixed document keys cannot be queried.
- No array update operators, no positional paths, no upsert.
- Clause limit: a field with a literal counts 1, each operator counts 1, each
  filter inside `$and`/`$or`/`$nor` counts 1, and the logical key counts 0.
- Several operators on one field are ANDed per operator, not per array
  element: `{"t": [1, 5]}` matches `{"$gt": 2, "$lt": 4}`. Per-element matching
  needs `$elemMatch` (out of scope).
- Nested `$not` is accepted. Its depth is bounded by `MAX_DEPTH`.
- Field paths are re-parsed (split, no allocation) on every evaluation. A
  compiled form is a follow-up with its own owned-data ADR.
- The planner narrows only on top-level `_id` uuid `$eq` and range operators.
  Any other `_id` operator (for example `$ne`) makes the plan a CollectionScan.
- Projection: an inclusion that leaves a parent empty keeps `{}`. `"_id": 1`
  alone returns only `_id`.
- `Trail`, `Segment` and `render` are duplicated between `src/catalog/schema.rs`
  and `src/query/filter.rs`. Unify later.
- REPL: `scan` and `query` lines are `<uuid> : <doc>`. Only the JSON body (not
  the whole line) can be inserted again.
