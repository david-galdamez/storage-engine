//! Push executor for `find`, `count`, `delete_many`, `update_many` and
//! `update_one`.
//!
//! `find` and `count` (ADR 0012, section 5) use only the public
//! `Database::find` and `Database::scan`. The write loop (ADR 0013) uses
//! `Database::write_model`.

use std::ops::{Bound, ControlFlow};

use super::QueryError;
use super::filter::Filter;
use super::plan::{Plan, plan};
use super::projection::Projection;
use super::update::Update;
use crate::catalog::database::{ModelRef, check_document};
use crate::catalog::indexing::maintain;
use crate::catalog::{CatalogError, Database};
use crate::document::{DocumentRef, Uuid};
use crate::index::spec::IndexRef;
use crate::storage::btree::overflow::read_value;
use crate::storage::engine::{Direction, EngineCursor};
use crate::storage::pager::disk::Pager;

/// Options of [`find`].
#[derive(Debug, Clone, Copy)]
pub struct FindOptions<'q> {
    /// Applied to each matched document before the callback sees it.
    pub projection: Option<&'q Projection<'q>>,
    /// Matched documents to skip first.
    pub skip: u64,
    /// Most matched documents to pass to the callback.
    pub limit: Option<u64>,
    /// `Forward` gives `_id` ascending, `Reverse` descending.
    pub direction: Direction,
}

impl Default for FindOptions<'_> {
    fn default() -> Self {
        Self {
            projection: None,
            skip: 0,
            limit: None,
            direction: Direction::Forward,
        }
    }
}

fn key_bound(b: &Bound<Uuid>) -> Bound<&[u8]> {
    b.as_ref().map(|id| id.as_bytes().as_slice())
}

/// Calls `f` for each document of `model` that matches `filter`, after `skip`
/// and up to `limit`, and returns how many documents were passed to `f`.
/// `f` returning `Break` stops the scan.
///
/// # Errors
/// `Catalog` (for example `ModelNotFound`), `Engine` or `Document` (a corrupt
/// document), or any error returned by `f`.
pub fn find(
    db: &Database,
    model: &str,
    filter: &Filter<'_>,
    options: FindOptions<'_>,
    mut f: impl FnMut(DocumentRef<'_>) -> Result<ControlFlow<()>, QueryError>,
) -> Result<u64, QueryError> {
    let plan = plan(filter);
    // Allowed owned buffers (ADR 0012): the reused value buffer and the reused
    // projection output, each allocated once for the whole call.
    let mut buf = Vec::new();
    let mut proj_buf = Vec::new();
    let (mut skipped, mut passed) = (0u64, 0u64);

    let mut visit = |bytes: &[u8]| -> Result<ControlFlow<()>, QueryError> {
        let doc = DocumentRef::parse(bytes)?;
        if !filter.matches(doc.root()) {
            return Ok(ControlFlow::Continue(()));
        }
        if skipped < options.skip {
            skipped = skipped.saturating_add(1);
            return Ok(ControlFlow::Continue(()));
        }
        let flow = match options.projection {
            Some(p) => {
                p.apply(doc.root(), &mut proj_buf)?;
                f(DocumentRef::parse(&proj_buf)?)?
            }
            None => f(doc)?,
        };
        passed = passed.saturating_add(1);
        if flow.is_break() || options.limit.is_some_and(|l| passed >= l) {
            return Ok(ControlFlow::Break(()));
        }
        Ok(ControlFlow::Continue(()))
    };

    // The model is still looked up so a missing model is an error.
    if options.limit == Some(0) {
        db.scan(model, Bound::Unbounded, Bound::Unbounded, options.direction)?;
        return Ok(0);
    }
    match plan {
        Plan::IdLookup(id) => {
            if db.find(model, id, &mut buf)? {
                let _flow = visit(&buf)?;
            }
        }
        // `plan()` never returns an `IndexScan`; executing one is step 9.
        Plan::IdRange { .. } | Plan::IndexScan { .. } | Plan::CollectionScan => {
            let (lower, upper) = match &plan {
                Plan::IdRange { lower, upper } => (key_bound(lower), key_bound(upper)),
                _ => (Bound::Unbounded, Bound::Unbounded),
            };
            let mut cursor = db.scan(model, lower, upper, options.direction)?;
            while cursor.next_entry(Some(&mut buf))?.is_some() {
                if visit(&buf)?.is_break() {
                    break;
                }
            }
        }
    }
    Ok(passed)
}

/// Counts the documents of `model` that match `filter`.
///
/// With an empty filter the scan asks for keys only (`next_entry(None)`), so
/// no value and no overflow page is read.
///
/// # Errors
/// As [`find`].
pub fn count(db: &Database, model: &str, filter: &Filter<'_>) -> Result<u64, QueryError> {
    if !filter.root().is_empty() {
        return find(db, model, filter, FindOptions::default(), |_| {
            Ok(ControlFlow::Continue(()))
        });
    }
    let mut cursor = db.scan(
        model,
        Bound::Unbounded,
        Bound::Unbounded,
        Direction::Forward,
    )?;
    let mut n = 0u64;
    while cursor.next_entry(None)?.is_some() {
        n = n.saturating_add(1);
    }
    Ok(n)
}

/// What a write loop does after a match (the result of `Writer::on_match`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// Nothing to write; the scan goes on.
    Continue,
    /// Write this document, then the scan goes on.
    Write,
    /// Nothing to write; the scan ends.
    Stop,
    /// Write this document, then the scan ends.
    WriteAndStop,
}

/// What a write loop does with each match. A trait and not two closures,
/// because an update needs the same output buffer in both phases.
trait Writer {
    /// Called for each document that matches, while the cursor is alive.
    /// `doc` is `None` when the scan reads keys only. Returns whether the
    /// document must be written and whether the scan goes on.
    fn on_match(&mut self, doc: Option<DocumentRef<'_>>) -> Result<Action, QueryError>;

    /// Writes the document `id`, after the cursor has been dropped. `old` is
    /// the stored document (the bytes `on_match` saw) and `indexes` are the
    /// indexes of the model, which the writer keeps in step in the same
    /// atomic operation. When the model has no index, a keys-only scan leaves
    /// `old` empty.
    fn write(
        &mut self,
        pager: &mut Pager,
        model: ModelRef<'_>,
        indexes: &[IndexRef<'_>],
        id: Uuid,
        old: &[u8],
    ) -> Result<(), QueryError>;
}

/// Scans `model` forward over the keys of `plan`, and for each match asked for
/// by `w.on_match` calls `w.write`. All inside the caller's one `atomic`.
///
/// The cursor borrows the pager, so it cannot be alive during a write. The
/// loop takes the id of the match out of the cursor scope (only a `Uuid`, never
/// a `DocumentRef`), drops the cursor, writes, and reopens it from
/// `Excluded(id)`. That costs one extra descent per write (ADR 0013). `_id`
/// never changes, so a document is visited once. `keys_only` skips the value
/// read, and `w.on_match` gets `None`; it is ignored for a model with indexes,
/// because index maintenance needs the old document to build its keys.
///
/// When the write is made, `buf` still holds the old document bytes, so they
/// are handed to `w.write` without a second read.
fn write_scan(
    pager: &mut Pager,
    model: ModelRef<'_>,
    plan: Plan,
    filter: &Filter<'_>,
    keys_only: bool,
    w: &mut impl Writer,
) -> Result<(), QueryError> {
    // Allowed owned buffer (ADR 0012): the reused value buffer.
    let mut buf = Vec::new();
    let indexes = model.index_list();
    let keys_only = keys_only && indexes.is_empty();

    let (lower, upper) = match plan {
        Plan::IdLookup(id) => {
            if model.tree.get(pager, id.as_bytes(), &mut buf)? {
                let doc = DocumentRef::parse(&buf)?;
                if filter.matches(doc.root())
                    && matches!(w.on_match(Some(doc))?, Action::Write | Action::WriteAndStop)
                {
                    w.write(pager, model, &indexes, id, &buf)?;
                }
            }
            return Ok(());
        }
        Plan::IdRange { lower, upper } => (lower, upper),
        // `plan()` never returns an `IndexScan`; executing one is step 9.
        Plan::IndexScan { .. } | Plan::CollectionScan => (Bound::Unbounded, Bound::Unbounded),
    };

    let mut last: Option<Uuid> = None;
    loop {
        let from = last.as_ref().map_or_else(
            || key_bound(&lower),
            |id| Bound::Excluded(id.as_bytes().as_slice()),
        );
        let found: Option<(Uuid, bool)> = {
            let mut cursor =
                model
                    .tree
                    .range(pager, from, key_bound(&upper), Direction::Forward)?;
            loop {
                let Some(cell) = cursor.next_entry()? else {
                    break None;
                };
                let key: [u8; 16] = cell.key.try_into().map_err(|_| CatalogError::IdMismatch)?;
                let id = Uuid::from_bytes(key);
                let action = if keys_only {
                    w.on_match(None)?
                } else {
                    buf.clear();
                    read_value(pager, cell.value, &mut buf)?;
                    let doc = DocumentRef::parse(&buf)?;
                    if !filter.matches(doc.root()) {
                        continue;
                    }
                    w.on_match(Some(doc))?
                };
                match action {
                    Action::Continue => {}
                    Action::Write => break Some((id, false)),
                    Action::WriteAndStop => break Some((id, true)),
                    Action::Stop => return Ok(()),
                }
            }
        };
        let Some((id, stop)) = found else {
            return Ok(());
        };
        w.write(pager, model, &indexes, id, &buf)?;
        if stop {
            return Ok(());
        }
        last = Some(id);
    }
}

/// Deletes the documents of `model` that match `filter` and returns how many.
///
/// It is one pager operation, all or nothing: an error aborts the whole call,
/// so no document is deleted. Does not sync.
///
/// With an empty filter and a model without indexes the scan reads keys only,
/// so no overflow page is read to find what to delete. A model with indexes
/// reads every document, because the index keys are built from it. Each
/// deletion also removes the index entries of the document, in the same
/// operation (ADR 0014, decision 6).
///
/// # Errors
/// `Catalog` (for example `ModelNotFound`, or `IdMismatch` for a key that is
/// not 16 bytes), `Engine` or `Document` (a corrupt document), or `Pager`.
pub fn delete_many(db: &mut Database, model: &str, filter: &Filter<'_>) -> Result<u64, QueryError> {
    struct Delete {
        deleted: u64,
    }
    impl Writer for Delete {
        fn on_match(&mut self, _doc: Option<DocumentRef<'_>>) -> Result<Action, QueryError> {
            Ok(Action::Write)
        }

        fn write(
            &mut self,
            pager: &mut Pager,
            model: ModelRef<'_>,
            indexes: &[IndexRef<'_>],
            id: Uuid,
            old: &[u8],
        ) -> Result<(), QueryError> {
            if !model.tree.delete(pager, id.as_bytes())? {
                return Err(CatalogError::NotFound.into());
            }
            if !indexes.is_empty() {
                maintain(pager, indexes, id.as_bytes(), Some(old), None)?;
            }
            self.deleted = self.deleted.saturating_add(1);
            Ok(())
        }
    }

    let plan = plan(filter);
    let keys_only = filter.root().is_empty();
    db.write_model(model, |pager, m| {
        let mut w = Delete { deleted: 0 };
        write_scan(pager, m, plan, filter, keys_only, &mut w)?;
        Ok(w.deleted)
    })
}

/// Result of [`update_many`] and [`update_one`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UpdateResult {
    /// Documents that matched the filter (and were visited).
    pub matched: u64,
    /// Matched documents whose content changed and were written.
    pub modified: u64,
}

/// The writer shared by `update_many` and `update_one`.
struct UpdateWriter<'u, 'q> {
    update: &'q Update<'u>,
    one: bool,
    result: UpdateResult,
    /// The reused output buffer: the rebuilt document between `on_match` and
    /// `write`.
    out: Vec<u8>,
}

impl Writer for UpdateWriter<'_, '_> {
    fn on_match(&mut self, doc: Option<DocumentRef<'_>>) -> Result<Action, QueryError> {
        let doc = doc.ok_or(CatalogError::IdMismatch)?;
        self.result.matched = self.result.matched.saturating_add(1);
        let applied = self.update.apply(doc.root(), &mut self.out)?;
        Ok(match (applied.changed, self.one) {
            (true, false) => Action::Write,
            (true, true) => Action::WriteAndStop,
            (false, false) => Action::Continue,
            (false, true) => Action::Stop,
        })
    }

    fn write(
        &mut self,
        pager: &mut Pager,
        model: ModelRef<'_>,
        indexes: &[IndexRef<'_>],
        id: Uuid,
        old: &[u8],
    ) -> Result<(), QueryError> {
        check_document(model.schema, id, &self.out)?;
        if !model.tree.put(pager, id.as_bytes(), &self.out)? {
            return Err(CatalogError::NotFound.into());
        }
        if !indexes.is_empty() {
            maintain(pager, indexes, id.as_bytes(), Some(old), Some(&self.out))?;
        }
        self.result.modified = self.result.modified.saturating_add(1);
        Ok(())
    }
}

fn run_update(
    db: &mut Database,
    model: &str,
    filter: &Filter<'_>,
    update: &Update<'_>,
    one: bool,
) -> Result<UpdateResult, QueryError> {
    // The plan is still the `_id` plan or a scan. The Halloween rule of ADR
    // 0014 (decision 9) only matters once an update can scan an index it is
    // changing (Phase 8, steps 8 and 9).
    let plan = plan(filter);
    db.write_model(model, |pager, m| {
        let mut w = UpdateWriter {
            update,
            one,
            result: UpdateResult::default(),
            out: Vec::new(),
        };
        write_scan(pager, m, plan, filter, false, &mut w)?;
        Ok(w.result)
    })
}

/// Applies `update` to every document of `model` that matches `filter`.
///
/// One pager operation, all or nothing: any error aborts the whole call and
/// the model is left as it was. A document the update does not change counts
/// as matched and is not written; if no document changes, nothing is logged.
/// Each rebuilt document is checked like an insert (`_id`, schema), and its
/// index entries are moved in the same operation (ADR 0014, decision 6). A
/// unique index is checked after each document (decision 11), so an update
/// that would need a temporary duplicate (swapping two unique values) fails
/// with `DuplicateKey`, and the whole call is aborted. Does not sync.
///
/// # Errors
/// `Catalog` (`ModelNotFound`, `Validation`, `IdMismatch`, `DuplicateKey`...),
/// `Engine`,
/// `Document` (a corrupt or too large document), `TypeMismatch`, `Overflow`
/// or `InvalidUpdate` from applying the update, or `Pager`.
pub fn update_many(
    db: &mut Database,
    model: &str,
    filter: &Filter<'_>,
    update: &Update<'_>,
) -> Result<UpdateResult, QueryError> {
    run_update(db, model, filter, update, false)
}

/// Like [`update_many`], but only for the first match in `_id` order. That
/// document counts as matched even if the update does not change it, and the
/// scan stops there.
///
/// # Errors
/// As [`update_many`].
pub fn update_one(
    db: &mut Database,
    model: &str,
    filter: &Filter<'_>,
    update: &Update<'_>,
) -> Result<UpdateResult, QueryError> {
    run_update(db, model, filter, update, true)
}
