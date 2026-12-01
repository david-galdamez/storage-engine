//! Typed errors for the catalog layer (ADR 0010). Variants are added as the
//! steps that need them land.

/// Errors from the catalog and its models.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    /// A model name breaks the naming rules. The text says which rule.
    #[error("Invalid model name: {0}")]
    InvalidName(&'static str),
    /// A validation schema breaks the rules of ADR 0011. `path` is the
    /// location in the schema (`properties.a.items.type`, empty for the root
    /// object itself). The path is an owned `String` built only on failure
    /// (ADR 0011, option 3).
    #[error("Invalid schema at '{path}': {reason}")]
    InvalidSchema {
        /// Where in the schema, as dotted keywords and property names.
        path: String,
        /// Which rule was broken.
        reason: &'static str,
    },
    /// A document does not match the model's schema. `path` is the field
    /// (`a.b.2`, array indexes as numbers, empty for the root). The path is
    /// an owned `String` built only on failure (ADR 0011, option 3).
    #[error("Document does not match the schema at '{path}': {rule}")]
    Validation {
        /// Where in the document.
        path: String,
        /// Which rule was broken.
        rule: &'static str,
    },
    /// The catalog holds bytes that break the rules of ADR 0010 (a descriptor
    /// that is not a valid document, or has the wrong keys or values).
    #[error("Corrupt catalog: {0}")]
    CorruptCatalog(&'static str),
    /// A document error, for example malformed schema JSON given to a model.
    #[error(transparent)]
    Document(#[from] crate::document::DocumentError),
    /// A pager error.
    #[error(transparent)]
    Pager(#[from] crate::storage::pager::error::PagerError),
    /// A B+Tree error.
    #[error(transparent)]
    Engine(#[from] crate::storage::btree::error::BTreeError),
    /// A model with this name already exists.
    #[error("Model already exists")]
    ModelExists,
    /// No model has this name.
    #[error("Model not found")]
    ModelNotFound,
    /// The `_id` inside a document is missing, is not a uuid, or differs from
    /// the key it is stored under.
    #[error("Document _id does not match the key")]
    IdMismatch,
    /// An insert found a document with this `_id` in the model.
    #[error("A document with this _id already exists")]
    DuplicateId,
    /// A replace found no document with this `_id` in the model.
    #[error("Document not found")]
    NotFound,
    /// The file has pages but no catalog (ADR 0010, option 8).
    #[error("File written before Phase 6: start a new file")]
    NoCatalog,
}
