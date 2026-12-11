//! Push executor for aggregation pipelines (ADR 0016, sections 6, 10, 12
//! and 14).
//!
//! `aggregate` plans the head `$match` (if any) like `find`, scans inside
//! `Database::read_model`, and pushes each candidate document through the
//! stages. `$match`, `$project`, `$skip` and `$limit` stream; `$count` blocks
//! and emits from `finish`.
//!
//! `Break` means "stop sending upstream". A stage returns it when it needs no
//! more input (`$limit`) or when the sink asked to stop; it travels back up
//! the chain to `read_scan`, which stops the B+Tree scan. `finish` is separate
//! and always visits every stage in order, so a blocking stage after a `Break`
//! still emits (`[$limit 2, $count]` counts 2).

use std::ops::ControlFlow;

use super::exec::{choose, read_scan};
use super::pipeline::{Pipeline, Stage};
use super::plan::{IndexKeys, Plan};
use super::{MAX_PIPELINE_STAGES, QueryError};
use crate::catalog::Database;
use crate::catalog::database::ModelRef;
use crate::document::{DocumentBuilder, DocumentRef};
use crate::storage::engine::Direction;

/// What the stages hand to the user callback.
type Flow = Result<ControlFlow<()>, QueryError>;

/// Per-stage cur: a counter and a reused output buffer.
///
/// `n` is the documents skipped (`$skip`), passed (`$limit`) or counted
/// (`$count`). `buf` holds the projected or `$count` output document.
#[derive(Debug, Default)]
struct State {
    n: u64,
    buf: Vec<u8>,
}

/// Sends `doc` through `stages`, then to `sink`. `slots` has one entry per
/// stage. Returns `Break` when no more input is wanted.
fn push(
    stages: &[Stage<'_>],
    slots: &mut [State],
    doc: DocumentRef<'_>,
    sink: &mut impl FnMut(DocumentRef<'_>) -> Flow,
) -> Flow {
    let (Some((stage, rest)), Some((cur, rest_slots))) =
        (stages.split_first(), slots.split_first_mut())
    else {
        return sink(doc);
    };
    match stage {
        Stage::Match(filter) => {
            if filter.matches(doc.root()) {
                push(rest, rest_slots, doc, sink)
            } else {
                Ok(ControlFlow::Continue(()))
            }
        }
        Stage::Project(projection) => {
            projection.apply(doc.root(), &mut cur.buf)?;
            push(rest, rest_slots, DocumentRef::parse(&cur.buf)?, sink)
        }
        Stage::Skip(n) => {
            if cur.n < *n {
                cur.n = cur.n.saturating_add(1);
                Ok(ControlFlow::Continue(()))
            } else {
                push(rest, rest_slots, doc, sink)
            }
        }
        Stage::Limit(n) => {
            if cur.n >= *n {
                return Ok(ControlFlow::Break(()));
            }
            let flow = push(rest, rest_slots, doc, sink)?;
            cur.n = cur.n.saturating_add(1);
            if flow.is_break() || cur.n >= *n {
                Ok(ControlFlow::Break(()))
            } else {
                Ok(ControlFlow::Continue(()))
            }
        }
        Stage::Count(_) => {
            cur.n = cur.n.saturating_add(1);
            Ok(ControlFlow::Continue(()))
        }
        // shortcut: `$sort` is rejected up front by `aggregate` until step 4.
        Stage::Sort(_) => Err(QueryError::InvalidPipeline {
            path: String::new(),
            reason: "$sort not supported yet",
        }),
    }
}

/// Flushes the blocking stages, in order. Every stage is visited even when a
/// downstream stage answered `Break` to an earlier flush, because a later
/// blocking stage still holds its own input.
fn finish(
    stages: &[Stage<'_>],
    slots: &mut [State],
    sink: &mut impl FnMut(DocumentRef<'_>) -> Flow,
) -> Result<(), QueryError> {
    let (Some((stage, rest)), Some((cur, rest_slots))) =
        (stages.split_first(), slots.split_first_mut())
    else {
        return Ok(());
    };
    if let Stage::Count(name) = stage
        && cur.n > 0
    {
        cur.buf.clear();
        let mut b = DocumentBuilder::new(&mut cur.buf);
        b.key(name)?;
        b.int64(i64::try_from(cur.n).unwrap_or(i64::MAX))?;
        b.finish()?;
        let _flow = push(rest, rest_slots, DocumentRef::parse(&cur.buf)?, sink)?;
    }
    finish(rest, rest_slots, sink)
}

/// The plan of the head stage: a `$match` at stage 0 is planned, anything else
/// scans the whole model (ADR 0016, section 10).
fn head_plan<'k, 'b: 'k>(
    stages: &[Stage<'_>],
    model: &ModelRef<'b>,
    keys: &'k mut IndexKeys,
) -> Plan<'k> {
    match stages.first() {
        Some(Stage::Match(filter)) => choose(filter, model, None, keys),
        _ => Plan::CollectionScan,
    }
}

/// Runs the pipeline `p` over `model` and calls `f` with each output document.
///
/// Returns how many documents were passed to `f`. `f` returning `Break` stops
/// the scan, and the blocking stages after it still flush, but `f` is not
/// called again.
///
/// Read only. Inside an open transaction it sees the transaction's writes, and
/// in a doomed transaction it fails with `TransactionAborted` (ADR 0016,
/// section 14).
///
/// # Errors
/// `InvalidPipeline` for a stage not supported yet (`$sort`), `Catalog` (for
/// example `ModelNotFound`), `Engine` or `Document` (a corrupt document, or an
/// output over the size limit), or any error returned by `f`.
pub fn aggregate(
    db: &Database,
    model: &str,
    p: &Pipeline<'_>,
    mut f: impl FnMut(DocumentRef<'_>) -> Flow,
) -> Result<u64, QueryError> {
    let stages = p.stages();
    // shortcut: remove when `$sort` lands (step 4).
    if let Some(i) = stages.iter().position(|s| matches!(s, Stage::Sort(_))) {
        return Err(QueryError::InvalidPipeline {
            path: format!("{i}.$sort"),
            reason: "$sort not supported yet",
        });
    }
    // One cur per stage, in a fixed array: no allocation until a stage
    // needs its buffer.
    let mut all: [State; MAX_PIPELINE_STAGES] = std::array::from_fn(|_| State::default());
    let slots = all
        .get_mut(..stages.len())
        .ok_or(QueryError::InvalidPipeline {
            path: String::new(),
            reason: "too many stages",
        })?;

    let (mut delivered, mut stopped) = (0u64, false);
    let mut sink = |doc: DocumentRef<'_>| -> Flow {
        if stopped {
            return Ok(ControlFlow::Break(()));
        }
        let flow = f(doc)?;
        delivered = delivered.saturating_add(1);
        stopped = flow.is_break();
        Ok(flow)
    };

    // Allowed owned buffer (ADR 0012): the reused value buffer of the scan.
    let mut buf = Vec::new();
    db.read_model(model, |pager, m| {
        let mut keys = IndexKeys::new();
        let plan = head_plan(stages, &m, &mut keys);
        read_scan(
            pager,
            m,
            plan,
            Direction::Forward,
            &mut buf,
            &mut |bytes: &[u8]| push(stages, slots, DocumentRef::parse(bytes)?, &mut sink),
        )?;
        finish(stages, slots, &mut sink)
    })?;
    Ok(delivered)
}

/// Calls `f` with the plan that [`aggregate`] would use to read `model`. It
/// reads no document.
///
/// # Errors
/// `Catalog` (for example `ModelNotFound`) or `Engine`.
pub fn explain_aggregate<R>(
    db: &Database,
    model: &str,
    p: &Pipeline<'_>,
    f: impl FnOnce(&Plan<'_>) -> R,
) -> Result<R, QueryError> {
    db.read_model(model, |_, m| {
        let mut keys = IndexKeys::new();
        Ok(f(&head_plan(p.stages(), &m, &mut keys)))
    })
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, ensure};

    use super::*;
    use crate::document::{Uuid, Value, json};
    use crate::query::parse_pipeline;
    use crate::storage::pager::disk::{Pager, PagerOptions};
    use crate::storage::pager::types::PageSize;
    use crate::storage::wal::log::SyncMode;

    fn id(n: u8) -> Uuid {
        Uuid::from_bytes([n; 16])
    }

    /// A database with model `m` holding `{"_id": id(n), "x": n}` for 1..=`n`.
    fn filled(dir: &std::path::Path, n: u8) -> anyhow::Result<Database> {
        let mut pager = Pager::create(
            &dir.join("t.db"),
            PagerOptions {
                page_size: PageSize::new(512)?,
            },
        )?;
        pager.set_sync_mode(SyncMode::Off);
        let mut db = Database::from_pager(pager)?;
        db.create_model("m", None)?;
        for k in 1..=n {
            let mut buf = Vec::new();
            let mut b = DocumentBuilder::new(&mut buf);
            b.key("_id")?;
            b.uuid(id(k))?;
            json::parse_into(&format!(r#"{{"x":{k}}}"#), &mut b)?;
            b.finish()?;
            db.insert("m", id(k), &buf)?;
        }
        Ok(db)
    }

    /// Runs `text` through the same scan as `aggregate`, and returns how many
    /// documents the B+Tree scan produced and how many reached the sink.
    fn scan_and_sink(db: &Database, text: &str) -> anyhow::Result<(u64, u64)> {
        let mut bytes = Vec::new();
        parse_pipeline(text, &mut bytes)?;
        let doc = DocumentRef::parse(&bytes)?;
        let Some(Value::Array(a)) = doc.root().get("pipeline") else {
            anyhow::bail!("no pipeline");
        };
        let p = Pipeline::new(a)?;
        let stages = p.stages();
        let mut all: [State; MAX_PIPELINE_STAGES] = std::array::from_fn(|_| State::default());
        let slots = all.get_mut(..stages.len()).context("slots")?;
        let (mut visited, mut emitted) = (0u64, 0u64);
        let mut sink = |_: DocumentRef<'_>| -> Flow {
            emitted = emitted.saturating_add(1);
            Ok(ControlFlow::Continue(()))
        };
        let mut buf = Vec::new();
        db.read_model("m", |pager, m| -> Result<(), QueryError> {
            read_scan(
                pager,
                m,
                Plan::CollectionScan,
                Direction::Forward,
                &mut buf,
                &mut |bytes: &[u8]| {
                    visited = visited.saturating_add(1);
                    push(stages, slots, DocumentRef::parse(bytes)?, &mut sink)
                },
            )
        })?;
        Ok((visited, emitted))
    }

    #[test]
    fn limit_stops_the_btree_scan() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = filled(dir.path(), 40)?;
        let cases = [
            (r#"[{"$limit": 3}]"#, 3, 3),
            (r#"[{"$match": {}}, {"$limit": 3}]"#, 3, 3),
            (r#"[{"$match": {"x": {"$gt": 10}}}, {"$limit": 2}]"#, 12, 2),
            (r#"[{"$skip": 5}, {"$limit": 2}]"#, 7, 2),
            (r#"[{"$limit": 3}, {"$skip": 1}]"#, 3, 2),
            (r#"[{"$limit": 100}]"#, 40, 40),
        ];
        for (text, scanned, sunk) in cases {
            let got = scan_and_sink(&db, text)?;
            ensure!(got == (scanned, sunk), "{text}: got {got:?}");
        }
        Ok(())
    }
}
