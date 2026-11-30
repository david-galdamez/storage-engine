//! Typed errors for the document layer (ADR 0008). Variants are added as the
//! steps that need them land.

/// Errors from building, parsing and generating documents and ids.
#[derive(Debug, thiserror::Error)]
pub enum DocumentError {
    /// A UUID string is malformed, or a UUID field is out of range.
    #[error("Invalid UUID")]
    BadUuid,
    /// An I/O error, for example reading the system randomness source.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
