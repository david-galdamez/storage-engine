//! The `_id` planner (ADR 0012, section 5). It only narrows the keys to read;
//! the executor still evaluates the whole filter on every candidate.

use std::cmp::Ordering;
use std::fmt;
use std::ops::Bound;

use super::filter::Filter;
use crate::document::{Uuid, Value};

/// How to find the candidate documents of a filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// Read one document by `_id`.
    IdLookup(Uuid),
    /// Scan the `_id` interval between the bounds (it may be empty).
    IdRange {
        /// Lower bound, in `_id` byte order.
        lower: Bound<Uuid>,
        /// Upper bound, in `_id` byte order.
        upper: Bound<Uuid>,
    },
    /// Scan every document.
    CollectionScan,
}

/// Keeps the tighter of two bounds of the same side: `want` is `Greater` for a
/// lower bound (the larger wins) and `Less` for an upper bound (the smaller
/// wins). On a tie `Excluded` wins.
fn tighten(cur: Bound<Uuid>, new: Bound<Uuid>, want: Ordering) -> Bound<Uuid> {
    match (cur, new) {
        (Bound::Unbounded, b) | (b, Bound::Unbounded) => b,
        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
            match b.cmp(&a) {
                o if o == want => new,
                Ordering::Equal if matches!(new, Bound::Excluded(_)) => new,
                _ => cur,
            }
        }
    }
}

/// Plans a filter.
///
/// Only a top-level `_id` takes part: a uuid literal or
/// `$eq` gives `IdLookup`; `$gt`/`$gte`/`$lt`/`$lte` with uuid literals give
/// `IdRange`. Anything else (a non-uuid literal, another operator, `_id` under
/// `$or` and friends) gives `CollectionScan`.
#[must_use]
pub fn plan(filter: &Filter<'_>) -> Plan {
    match filter.root().get("_id") {
        Some(Value::Uuid(id)) => Plan::IdLookup(id),
        Some(Value::Object(ops)) => {
            let (mut eq, mut lower, mut upper) = (None, Bound::Unbounded, Bound::Unbounded);
            let mut seen = false;
            for (op, value) in &ops {
                let Value::Uuid(id) = value else {
                    return Plan::CollectionScan;
                };
                match op {
                    "$eq" => eq = Some(id),
                    "$gt" => lower = tighten(lower, Bound::Excluded(id), Ordering::Greater),
                    "$gte" => lower = tighten(lower, Bound::Included(id), Ordering::Greater),
                    "$lt" => upper = tighten(upper, Bound::Excluded(id), Ordering::Less),
                    "$lte" => upper = tighten(upper, Bound::Included(id), Ordering::Less),
                    _ => return Plan::CollectionScan,
                }
                seen = true;
            }
            match (eq, seen) {
                (Some(id), _) => Plan::IdLookup(id),
                (None, true) => Plan::IdRange { lower, upper },
                (None, false) => Plan::CollectionScan,
            }
        }
        _ => Plan::CollectionScan,
    }
}

fn write_bound(
    f: &mut fmt::Formatter<'_>,
    b: &Bound<Uuid>,
    open: &str,
    closed: &str,
) -> fmt::Result {
    match b {
        Bound::Unbounded => f.write_str("unbounded"),
        Bound::Included(id) => write!(f, "{closed} {id}"),
        Bound::Excluded(id) => write!(f, "{open} {id}"),
    }
}

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdLookup(id) => write!(f, "IdLookup {id}"),
            Self::IdRange { lower, upper } => {
                f.write_str("IdRange lower ")?;
                write_bound(f, lower, ">", ">=")?;
                f.write_str(", upper ")?;
                write_bound(f, upper, "<", "<=")
            }
            Self::CollectionScan => f.write_str("CollectionScan"),
        }
    }
}
