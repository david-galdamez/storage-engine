//! The model descriptor (ADR 0010): the value stored in the catalog tree for
//! each model. One document, `{"root": <int64>, "schema": <object>?}`.
//!
//! Decoding is strict. A descriptor that does not parse as a document is
//! reported as [`CatalogError::CorruptCatalog`], not as a `DocumentError`: at
//! this layer the bytes came from the catalog, so the file is damaged.

use crate::catalog::error::CatalogError;
use crate::catalog::schema::check_schema;
use crate::document::{DocumentBuilder, DocumentRef, ObjectRef, Value, json};
use crate::storage::pager::types::PageId;

/// A parsed descriptor, borrowing the bytes it was parsed from.
#[derive(Debug, Clone, Copy)]
pub struct Descriptor<'a> {
    /// Root page of the model's tree. Never page 0.
    pub root: PageId,
    /// The validation schema, if the model has one.
    pub schema: Option<ObjectRef<'a>>,
}

impl<'a> Descriptor<'a> {
    /// Decodes a descriptor strictly: only the keys `root` and `schema`,
    /// `root` an int64 in `1..=u32::MAX`, `schema` an object.
    ///
    /// # Errors
    ///
    /// [`CatalogError::CorruptCatalog`] for bytes that are not a document and
    /// for any rule above that is broken.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, CatalogError> {
        let doc = DocumentRef::parse(bytes)
            .map_err(|_| CatalogError::CorruptCatalog("descriptor is not a valid document"))?;
        let mut root = None;
        let mut schema = None;
        for (key, value) in &doc.root() {
            match (key, value) {
                ("root", Value::Int64(n)) => root = Some(n),
                ("root", _) => {
                    return Err(CatalogError::CorruptCatalog(
                        "descriptor root is not an int64",
                    ));
                }
                ("schema", Value::Object(s)) => schema = Some(s),
                ("schema", _) => {
                    return Err(CatalogError::CorruptCatalog(
                        "descriptor schema is not an object",
                    ));
                }
                _ => return Err(CatalogError::CorruptCatalog("unknown descriptor key")),
            }
        }
        let root = root.ok_or(CatalogError::CorruptCatalog("descriptor has no root"))?;
        let root =
            u32::try_from(root)
                .ok()
                .filter(|n| *n != 0)
                .ok_or(CatalogError::CorruptCatalog(
                    "descriptor root is out of range",
                ))?;

        Ok(Self {
            root: PageId::new(root),
            schema,
        })
    }
}

/// Appends the descriptor of a model and returns the document length.
///
/// `root` is the tree root and `schema_json` an optional schema as JSON text.
/// The schema is checked ([`check_schema`]) before this returns, so an
/// invalid schema is never stored. On error `out` may hold partial bytes:
/// discard it.
///
/// # Errors
///
/// [`CatalogError::Document`] for malformed schema JSON or a builder error,
/// and [`CatalogError::InvalidSchema`] if the schema breaks ADR 0011.
pub fn encode(
    root: PageId,
    schema_json: Option<&str>,
    out: &mut Vec<u8>,
) -> Result<usize, CatalogError> {
    let start = out.len();
    let mut b = DocumentBuilder::new(out);
    b.key("root")?;
    b.int64(i64::from(root.get()))?;
    if let Some(text) = schema_json {
        b.key("schema")?;
        b.begin_object()?;
        json::parse_into(text, &mut b)?;
        b.end()?;
    }
    let len = b.finish()?;

    if schema_json.is_some() {
        let written = out.get(start..).unwrap_or_default();
        if let Some(schema) = Descriptor::parse(written)?.schema {
            check_schema(schema)?;
        }
    }

    Ok(len)
}
