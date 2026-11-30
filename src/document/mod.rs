//! Document layer: binary document format, `_id` generation, JSON in and out.
//!
//! See ADR 0008 (`docs/decisions/0008-document-format.md`). This layer sits
//! above `storage` and does not change the pager, the WAL or the engine trait.

pub mod error;
pub mod uuid;

pub use error::DocumentError;
pub use uuid::Uuid;
