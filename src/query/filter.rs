//! Filter grammar check (ADR 0012). `Filter::new` validates the whole filter
//! once and keeps the borrowed root; nothing is built or allocated on success.
//!
//! Clauses are counted against `MAX_FILTER_CLAUSES` as follows: each field
//! clause with a literal counts 1, each operator inside an operator object
//! counts 1 (a `$not` counts 1 plus the operators inside it), and each
//! filter inside `$and`/`$or`/`$nor` counts 1 (the logical key itself counts
//! 0), plus whatever that filter contains.
//!
//! The location of a problem is a stack-allocated [`Trail`], rendered to a
//! `String` only on failure. Recursion is bounded by the document depth
//! (`MAX_DEPTH`).

use super::path::FieldPath;
use super::{MAX_FILTER_CLAUSES, MAX_IN_LEN, QueryError};
use crate::document::{ObjectRef, TYPE_NAMES, Value};

/// One step of a filter location.
#[derive(Debug, Clone, Copy)]
enum Segment<'a> {
    Key(&'a str),
    Index(usize),
}

/// Location of the value being checked, as a linked list on the call stack.
#[derive(Debug, Clone, Copy)]
struct Trail<'t, 'a> {
    parent: Option<&'t Self>,
    segment: Segment<'a>,
}

fn render(trail: Option<&Trail<'_, '_>>, out: &mut String) {
    if let Some(t) = trail {
        render(t.parent, out);
        if !out.is_empty() {
            out.push('.');
        }
        match t.segment {
            Segment::Key(k) => out.push_str(k),
            Segment::Index(i) => out.push_str(&i.to_string()),
        }
    }
}

fn invalid(trail: Option<&Trail<'_, '_>>, reason: &'static str) -> QueryError {
    let mut path = String::new();
    render(trail, &mut path);
    QueryError::InvalidFilter { path, reason }
}

/// A grammar-checked filter, borrowed from its parsed document.
#[derive(Debug, Clone, Copy)]
pub struct Filter<'f> {
    root: ObjectRef<'f>,
}

impl<'f> Filter<'f> {
    /// Checks every grammar rule of ADR 0012 and counts clauses.
    ///
    /// # Errors
    /// `InvalidFilter` with the filter location (for example `$or.1.age.$gt`)
    /// for an unknown operator, a malformed argument, a mixed operator object,
    /// a bad path, an `$in`/`$nin` list over `MAX_IN_LEN`, or more than
    /// `MAX_FILTER_CLAUSES` clauses.
    pub fn new(root: ObjectRef<'f>) -> Result<Self, QueryError> {
        let mut count = 0usize;
        check_filter(root, None, &mut count)?;
        Ok(Self { root })
    }

    /// The borrowed filter document.
    #[must_use]
    pub const fn root(&self) -> ObjectRef<'f> {
        self.root
    }
}

/// Counts one clause; fails when the limit is passed.
fn bump(trail: Option<&Trail<'_, '_>>, count: &mut usize) -> Result<(), QueryError> {
    *count = count.saturating_add(1);
    if *count > MAX_FILTER_CLAUSES {
        return Err(invalid(trail, "too many filter clauses"));
    }
    Ok(())
}

fn check_filter(
    filter: ObjectRef<'_>,
    trail: Option<&Trail<'_, '_>>,
    count: &mut usize,
) -> Result<(), QueryError> {
    for (key, value) in &filter {
        let here = Trail {
            parent: trail,
            segment: Segment::Key(key),
        };
        if key.starts_with('$') {
            match key {
                "$and" | "$or" | "$nor" => check_logical(value, &here, count)?,
                _ => return Err(invalid(Some(&here), "unknown top-level operator")),
            }
        } else {
            FieldPath::parse(key).map_err(|reason| invalid(Some(&here), reason))?;
            check_clause(value, &here, count)?;
        }
    }
    Ok(())
}

fn check_logical(
    value: Value<'_>,
    trail: &Trail<'_, '_>,
    count: &mut usize,
) -> Result<(), QueryError> {
    let Value::Array(branches) = value else {
        return Err(invalid(Some(trail), "logical operator needs an array"));
    };
    if branches.is_empty() {
        return Err(invalid(
            Some(trail),
            "logical operator needs a non-empty array",
        ));
    }
    for (i, branch) in branches.iter().enumerate() {
        let here = Trail {
            parent: Some(trail),
            segment: Segment::Index(i),
        };
        let Value::Object(sub) = branch else {
            return Err(invalid(Some(&here), "branch must be a filter object"));
        };
        bump(Some(&here), count)?;
        check_filter(sub, Some(&here), count)?;
    }
    Ok(())
}

/// What a value object is: equality with a document, or operators.
enum Shape {
    Literal,
    Operators,
    Mixed,
}

fn shape(o: ObjectRef<'_>) -> Shape {
    let (mut ops, mut plain) = (false, false);
    for (k, _) in &o {
        if k.starts_with('$') {
            ops = true;
        } else {
            plain = true;
        }
    }
    match (ops, plain) {
        (true, true) => Shape::Mixed,
        (true, false) => Shape::Operators,
        _ => Shape::Literal,
    }
}

fn check_clause(
    value: Value<'_>,
    trail: &Trail<'_, '_>,
    count: &mut usize,
) -> Result<(), QueryError> {
    if let Value::Object(o) = value {
        match shape(o) {
            Shape::Literal => {}
            Shape::Operators => return check_operators(o, trail, count),
            Shape::Mixed => {
                return Err(invalid(Some(trail), "mixes operators and plain keys"));
            }
        }
    }
    bump(Some(trail), count)
}

fn check_operators(
    ops: ObjectRef<'_>,
    trail: &Trail<'_, '_>,
    count: &mut usize,
) -> Result<(), QueryError> {
    for (op, arg) in &ops {
        let here = Trail {
            parent: Some(trail),
            segment: Segment::Key(op),
        };
        bump(Some(&here), count)?;
        match op {
            "$eq" | "$ne" | "$gt" | "$gte" | "$lt" | "$lte" => {}
            "$in" | "$nin" => match arg {
                Value::Array(a) if a.len() <= MAX_IN_LEN => {}
                Value::Array(_) => return Err(invalid(Some(&here), "list is too long")),
                _ => return Err(invalid(Some(&here), "needs an array")),
            },
            "$exists" => {
                if !matches!(arg, Value::Bool(_)) {
                    return Err(invalid(Some(&here), "$exists needs a bool"));
                }
            }
            "$type" => check_type(arg, &here)?,
            "$not" => match arg {
                Value::Object(o) if !o.is_empty() && matches!(shape(o), Shape::Operators) => {
                    check_operators(o, &here, count)?;
                }
                _ => return Err(invalid(Some(&here), "$not needs an operator object")),
            },
            _ => return Err(invalid(Some(&here), "unknown operator")),
        }
    }
    Ok(())
}

fn check_type(arg: Value<'_>, here: &Trail<'_, '_>) -> Result<(), QueryError> {
    let known = |v: Value<'_>| matches!(v, Value::String(n) if TYPE_NAMES.contains(&n));
    match arg {
        Value::Array(names) => {
            if names.is_empty() {
                return Err(invalid(Some(here), "type list is empty"));
            }
            if !names.iter().all(known) {
                return Err(invalid(Some(here), "unknown type name"));
            }
        }
        single if known(single) => {}
        _ => return Err(invalid(Some(here), "unknown type name")),
    }
    Ok(())
}
