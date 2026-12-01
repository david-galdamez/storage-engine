//! Typed errors for the catalog layer (ADR 0010). Variants are added as the
//! steps that need them land.

/// Errors from the catalog and its models.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    /// A model name breaks the naming rules. The text says which rule.
    #[error("Invalid model name: {0}")]
    InvalidName(&'static str),
}
