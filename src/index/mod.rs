//! Secondary indexes (Phase 8, ADR 0014).
//!
//! This layer sits above `document` and below `catalog`. It does not change
//! the pager, the WAL, the node format, the document format or the
//! `StorageEngine` trait. Step 1 holds only the key encoding in [`key`].

pub mod key;

pub use key::{KeyError, encode_value};
