//! Index tree helpers: backfill, the unique probe and the consistency check
//! (ADR 0014, decisions 4, 7 and 12).
//!
//! Indexes are only kept in step with their model by `create_index` (the
//! backfill). Until the write path maintains them (Phase 8, step 5), a
//! document written after `create_index` is not in the index, and
//! [`verify_indexes`] reports the mismatch.

use std::ops::Bound;

use crate::catalog::descriptor::Descriptor;
use crate::catalog::error::CatalogError;
use crate::document::DocumentRef;
use crate::index::spec::{ID_LEN, IndexRef, build_key};
use crate::storage::btree::BTree;
use crate::storage::btree::node::max_key_len;
use crate::storage::btree::overflow::read_value;
use crate::storage::engine::Direction;
use crate::storage::pager::disk::Pager;

/// Returns whether another entry of `tree` has the same field prefix as `key`
/// (`key` without its trailing `_id`) but a different `_id`: the unique probe
/// of ADR 0014, decision 4. An entry equal to `key` itself is skipped, so the
/// probe works before an insert and when checking an existing entry.
///
/// # Errors
///
/// [`CatalogError::CorruptCatalog`] if `key` is shorter than an `_id`, or a
/// tree error.
pub fn has_duplicate(pager: &Pager, tree: BTree, key: &[u8]) -> Result<bool, CatalogError> {
    let prefix = key
        .len()
        .checked_sub(ID_LEN)
        .and_then(|n| key.get(..n))
        .ok_or(CatalogError::CorruptCatalog("index key has no _id"))?;
    let mut cursor = tree.range(
        pager,
        Bound::Included(prefix),
        Bound::Unbounded,
        Direction::Forward,
    )?;
    while let Some(cell) = cursor.next_entry()? {
        if !cell.key.starts_with(prefix) {
            return Ok(false);
        }
        if cell.key != key {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Fills the empty `index` tree from every document of `model`, inside the
/// caller's atomic operation.
///
/// Re-seek loop (ADR 0013): the cursor borrows the pager, so each round reads
/// one document, builds its key into the reused `key` buffer, drops the cursor
/// and then writes. The next round reopens the cursor from `Excluded(id)`.
/// Two buffers are reused for all documents.
///
/// # Errors
///
/// [`CatalogError::DuplicateKey`] (unique index), [`CatalogError::IndexedArray`],
/// [`CatalogError::IndexKeyTooLarge`], or a document, pager or tree error. The
/// caller aborts the operation on any error.
pub fn backfill(
    pager: &mut Pager,
    model: BTree,
    index: BTree,
    fields: &[&str],
    unique: bool,
) -> Result<(), CatalogError> {
    let max = max_key_len(pager.page_size());
    // Allowed owned buffers (ADR 0014): reused for every document.
    let mut doc = Vec::new();
    let mut key = Vec::new();
    let mut last: Option<[u8; ID_LEN]> = None;
    loop {
        let from = last
            .as_ref()
            .map_or(Bound::Unbounded, |id| Bound::Excluded(id.as_slice()));
        let found = {
            let mut cursor = model.range(pager, from, Bound::Unbounded, Direction::Forward)?;
            match cursor.next_entry()? {
                None => None,
                Some(cell) => {
                    let id: [u8; ID_LEN] =
                        cell.key.try_into().map_err(|_| CatalogError::IdMismatch)?;
                    doc.clear();
                    read_value(pager, cell.value, &mut doc)?;
                    let parsed = DocumentRef::parse(&doc)?;
                    build_key(fields.iter().copied(), parsed.root(), &id, max, &mut key)?;
                    Some(id)
                }
            }
        };
        let Some(id) = found else {
            return Ok(());
        };
        if unique && has_duplicate(pager, index, &key)? {
            return Err(CatalogError::DuplicateKey);
        }
        index.put(pager, &key, &[])?;
        last = Some(id);
    }
}

/// Checks the indexes of one model against its documents (ADR 0014,
/// decision 12): every document's key is in each index, a unique index has no
/// two entries with the same prefix, and each index has exactly as many
/// entries as the model has documents. The trees must already be structurally
/// valid ([`verify_file`](crate::storage::btree::verify_file)).
///
/// # Errors
///
/// [`CatalogError::CorruptCatalog`] for a mismatch, or a tree or document
/// error.
pub fn verify_indexes(
    pager: &Pager,
    model: BTree,
    descriptor: &Descriptor<'_>,
) -> Result<(), CatalogError> {
    // At most MAX_INDEXES small views, once per model.
    let mut trees: Vec<(IndexRef<'_>, BTree)> = Vec::new();
    for ix in descriptor.indexes() {
        trees.push((ix, BTree::open(pager, ix.root())?));
    }
    if trees.is_empty() {
        return Ok(());
    }

    let max = max_key_len(pager.page_size());
    let mut doc = Vec::new();
    let mut key = Vec::new();
    let mut probe = Vec::new();
    let mut docs = 0usize;
    let mut cursor = model.range(
        pager,
        Bound::Unbounded,
        Bound::Unbounded,
        Direction::Forward,
    )?;
    while let Some(cell) = cursor.next_entry()? {
        let id: [u8; ID_LEN] = cell.key.try_into().map_err(|_| CatalogError::IdMismatch)?;
        doc.clear();
        read_value(pager, cell.value, &mut doc)?;
        let parsed = DocumentRef::parse(&doc)?;
        docs = docs.saturating_add(1);
        for (ix, tree) in &trees {
            build_key(ix.fields(), parsed.root(), &id, max, &mut key)
                .map_err(|_| CatalogError::CorruptCatalog("document does not fit its index"))?;
            if !tree.get(pager, &key, &mut probe)? {
                return Err(CatalogError::CorruptCatalog("index entry is missing"));
            }
            if ix.unique() && has_duplicate(pager, *tree, &key)? {
                return Err(CatalogError::CorruptCatalog(
                    "unique index has a duplicate key",
                ));
            }
        }
    }

    for (_, tree) in &trees {
        let mut entries = 0usize;
        let mut cursor = tree.range(
            pager,
            Bound::Unbounded,
            Bound::Unbounded,
            Direction::Forward,
        )?;
        while cursor.next_entry()?.is_some() {
            entries = entries.saturating_add(1);
        }
        if entries != docs {
            return Err(CatalogError::CorruptCatalog(
                "index entry count differs from the document count",
            ));
        }
    }
    Ok(())
}
