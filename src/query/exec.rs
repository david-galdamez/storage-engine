//! Push executor for `find` and `count` (ADR 0012, section 5). It uses only
//! the public `Database::find` and `Database::scan`.

use std::ops::{Bound, ControlFlow};

use super::QueryError;
use super::filter::Filter;
use super::plan::{Plan, plan};
use super::projection::Projection;
use crate::catalog::Database;
use crate::document::{DocumentRef, Uuid};
use crate::storage::engine::{Direction, EngineCursor};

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
        Plan::IdRange { .. } | Plan::CollectionScan => {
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
