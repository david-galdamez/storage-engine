//! Partial updates (ADR 0013): `$set`, `$unset` and `$inc`.
//!
//! `Update::new` validates the update document once, without any target
//! document. It only reads the borrowed update, so it allocates nothing
//! unless it fails (the error path string).

use super::path::{FieldPath, overlaps};
use super::{MAX_UPDATE_PATHS, QueryError};
use crate::document::{ObjectRef, Value};

/// A validated update, borrowed from its parsed document. Each field holds
/// the argument object of one operator, if the update has it.
#[derive(Debug, Clone, Copy)]
pub struct Update<'u> {
    set: Option<ObjectRef<'u>>,
    unset: Option<ObjectRef<'u>>,
    inc: Option<ObjectRef<'u>>,
}

const fn invalid(path: String, reason: &'static str) -> QueryError {
    QueryError::InvalidUpdate { path, reason }
}

/// The location `$op.path` of a path inside an operator.
fn at(op: &str, path: &str) -> String {
    format!("{op}.{path}")
}

impl<'u> Update<'u> {
    /// Checks an update document (ADR 0013, "Checks in `Update::new`").
    ///
    /// # Errors
    /// `InvalidUpdate` when the root is empty, a root key is not `$set`,
    /// `$unset` or `$inc`, an operator argument is not a non-empty object, a
    /// path is invalid, a `$inc` value is not a number, there are more than
    /// `MAX_UPDATE_PATHS` paths, or two paths are equal or one is a
    /// segment-wise prefix of the other (across operators). `ImmutableId` when
    /// a path starts with `_id`.
    pub fn new(root: ObjectRef<'u>) -> Result<Self, QueryError> {
        let mut up = Self {
            set: None,
            unset: None,
            inc: None,
        };
        let mut n_ops = 0usize;
        let mut n_paths = 0usize;
        for (key, v) in &root {
            n_ops = n_ops.saturating_add(1);
            let slot = match key {
                "$set" => &mut up.set,
                "$unset" => &mut up.unset,
                "$inc" => &mut up.inc,
                k if k.starts_with('$') => {
                    return Err(invalid(k.to_owned(), "unknown update operator"));
                }
                k => {
                    return Err(invalid(k.to_owned(), "use replace for a whole document"));
                }
            };
            let Value::Object(args) = v else {
                return Err(invalid(
                    key.to_owned(),
                    "operator argument must be an object",
                ));
            };
            if (&args).into_iter().next().is_none() {
                return Err(invalid(key.to_owned(), "operator argument is empty"));
            }
            for (path, value) in &args {
                n_paths = n_paths.saturating_add(1);
                if n_paths > MAX_UPDATE_PATHS {
                    return Err(invalid(String::new(), "too many update paths"));
                }
                FieldPath::parse(path).map_err(|reason| invalid(at(key, path), reason))?;
                if path.split('.').next() == Some("_id") {
                    return Err(QueryError::ImmutableId);
                }
                if key == "$inc" && !matches!(value, Value::Int64(_) | Value::Float64(_)) {
                    return Err(invalid(at(key, path), "$inc value must be a number"));
                }
            }
            *slot = Some(args);
        }
        if n_ops == 0 {
            return Err(invalid(String::new(), "update has no operator"));
        }
        up.check_conflicts()?;
        Ok(up)
    }

    /// Every `(operator, path)` pair, in operator order then key order.
    fn paths(&self) -> impl Iterator<Item = (&'static str, &'u str)> {
        [
            ("$set", self.set),
            ("$unset", self.unset),
            ("$inc", self.inc),
        ]
        .into_iter()
        .filter_map(|(op, args)| args.map(|a| (op, a)))
        .flat_map(|(op, args)| args.into_iter().map(move |(path, _)| (op, path)))
    }

    /// Rejects equal or nested paths across all operators. O(n^2) over at
    /// most `MAX_UPDATE_PATHS` paths.
    fn check_conflicts(&self) -> Result<(), QueryError> {
        for (i, (_, a)) in self.paths().enumerate() {
            for (op, b) in self.paths().skip(i.saturating_add(1)) {
                if overlaps(a, b) {
                    return Err(invalid(at(op, b), "path conflicts with another path"));
                }
            }
        }
        Ok(())
    }
}
