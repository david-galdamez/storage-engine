//! The database: a pager file with a catalog tree and one tree per model
//! (ADR 0010).
//!
//! The file header `catalog_root` points to the catalog tree, a B+Tree whose
//! keys are model names and whose values are descriptors
//! ([`descriptor`](crate::catalog::descriptor)). There is no catalog cache:
//! every operation reads the catalog (ADR 0010, Q13).

// shortcut: catalog bound to the B+Tree engine, generalize when a second engine exists

use std::ops::Bound;
use std::path::Path;

use crate::catalog::descriptor::{self, Descriptor};
use crate::catalog::error::CatalogError;
use crate::catalog::name::ModelName;
use crate::catalog::schema::validate;
use crate::document::{DocumentRef, ObjectRef, Uuid};
use crate::storage::btree::{BTree, BTreeEngine, BTreeScan, TreeStats, verify_file};
use crate::storage::engine::{Direction, EngineCursor, StorageEngine};
use crate::storage::pager::disk::{Pager, PagerOptions};
use crate::storage::pager::error::PagerError;

/// A database file: the engine and the root of the catalog tree.
#[derive(Debug)]
pub struct Database {
    engine: BTreeEngine,
    catalog: BTree,
}

/// The tree and schema of one model, handed out by [`Database::write_model`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct ModelRef<'b> {
    /// The model's tree.
    pub(crate) tree: BTree,
    /// The validation schema, borrowed from the descriptor buffer.
    pub(crate) schema: Option<ObjectRef<'b>>,
}

/// Checks a document before it is written under `id`: it parses, its `_id` is
/// `id`, and it matches `schema` when there is one (ADR 0011).
///
/// # Errors
///
/// [`CatalogError::Document`], [`CatalogError::IdMismatch`] or
/// [`CatalogError::Validation`].
pub(crate) fn check_document(
    schema: Option<ObjectRef<'_>>,
    id: Uuid,
    doc: &[u8],
) -> Result<(), CatalogError> {
    let parsed = DocumentRef::parse(doc)?;
    if parsed.id() != Some(id) {
        return Err(CatalogError::IdMismatch);
    }
    if let Some(schema) = schema {
        validate(schema, parsed.root())?;
    }
    Ok(())
}

/// Creates the catalog tree and records it in the file header, as one pager
/// operation. It lands at page 1 in a new file.
fn bootstrap(pager: &mut Pager) -> Result<BTree, CatalogError> {
    pager.atomic(|p| {
        let tree = BTree::create(p)?;
        p.set_catalog_root(Some(tree.root()))?;
        Ok(tree)
    })
}

/// Reads the descriptor of `name` from the catalog into `buf` and parses it.
fn lookup<'b>(
    catalog: BTree,
    pager: &Pager,
    name: &ModelName<'_>,
    buf: &'b mut Vec<u8>,
) -> Result<Descriptor<'b>, CatalogError> {
    buf.clear();
    if !catalog.get(pager, name.as_bytes(), buf)? {
        return Err(CatalogError::ModelNotFound);
    }
    Descriptor::parse(buf)
}

impl Database {
    /// Creates a new database file with an empty catalog, and syncs it.
    ///
    /// # Errors
    ///
    /// A [`CatalogError::Pager`] if the file cannot be created (it exists, or
    /// a `-wal` file is there), or an error from creating the catalog.
    pub fn create(path: &Path, options: PagerOptions) -> Result<Self, CatalogError> {
        Self::from_pager(Pager::create(path, options)?)
    }

    /// Opens the database at `path`, recovering from the WAL if needed.
    ///
    /// # Errors
    ///
    /// See [`Database::from_pager`], plus the errors of [`Pager::open`].
    pub fn open(path: &Path) -> Result<Self, CatalogError> {
        Self::from_pager(Pager::open(path)?)
    }

    /// Builds a database over `pager`. With a `catalog_root` the catalog is
    /// opened. A file that is only the header (a crash right after
    /// `Pager::create`) gets its catalog now, and is synced.
    ///
    /// # Errors
    ///
    /// [`CatalogError::NoCatalog`] if there is no `catalog_root` and the file
    /// has other pages (written before Phase 6), or a pager or tree error.
    pub fn from_pager(mut pager: Pager) -> Result<Self, CatalogError> {
        if let Some(root) = pager.catalog_root() {
            let catalog = BTree::open(&pager, root)?;
            return Ok(Self {
                engine: BTreeEngine::new(pager),
                catalog,
            });
        }
        if pager.page_count() != 1 {
            return Err(CatalogError::NoCatalog);
        }
        let catalog = bootstrap(&mut pager)?;
        pager.sync()?;

        Ok(Self {
            engine: BTreeEngine::new(pager),
            catalog,
        })
    }

    /// Creates a model: a new empty tree and its descriptor in the catalog,
    /// as one pager operation. Any error aborts it, so the file is left as it
    /// was (same page count, nothing logged). Does not sync.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelExists`],
    /// [`CatalogError::Document`] for malformed schema JSON,
    /// [`CatalogError::InvalidSchema`], or a pager or tree error.
    pub fn create_model(
        &mut self,
        name: &str,
        schema_json: Option<&str>,
    ) -> Result<(), CatalogError> {
        let name = ModelName::parse(name)?;
        let catalog = self.catalog;
        self.engine.pager_mut().atomic(|p| {
            let mut buf = Vec::new();
            if catalog.get(p, name.as_bytes(), &mut buf)? {
                return Err(CatalogError::ModelExists);
            }
            let tree = BTree::create(p)?;
            buf.clear();
            descriptor::encode(tree.root(), schema_json, &[], &mut buf)?;
            catalog.put(p, name.as_bytes(), &buf)?;
            Ok(())
        })
    }

    /// Drops a model: frees every page of its tree, overflow chains included
    /// ([`BTree::destroy`]), and deletes its descriptor from the catalog, as
    /// one pager operation. Any error aborts it, so the file is left as it
    /// was. Does not sync.
    ///
    /// The whole drop is one WAL record with an image of every freed page
    /// (ADR 0010, Consequences).
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::CorruptCatalog`] for a bad descriptor, or a pager or
    /// tree error.
    pub fn drop_model(&mut self, name: &str) -> Result<(), CatalogError> {
        let name = ModelName::parse(name)?;
        let catalog = self.catalog;
        self.engine.pager_mut().atomic(|p| {
            let mut buf = Vec::new();
            if !catalog.get(p, name.as_bytes(), &mut buf)? {
                return Err(CatalogError::ModelNotFound);
            }
            let root = Descriptor::parse(&buf)?.root;
            BTree::open(p, root)?.destroy(p)?;
            catalog.delete(p, name.as_bytes())?;
            Ok(())
        })
    }

    /// Inserts the document `doc` under `id` in `model`, as one pager
    /// operation. Does not sync.
    ///
    /// # Errors
    ///
    /// [`CatalogError::DuplicateId`] if `id` exists (the operation aborts, so
    /// the old value is kept), plus the errors of [`Database::replace`] other
    /// than `NotFound`.
    pub fn insert(&mut self, model: &str, id: Uuid, doc: &[u8]) -> Result<(), CatalogError> {
        self.put_document(model, id, doc, false)
    }

    /// Replaces the document stored under `id` in `model` with `doc`, as one
    /// pager operation. `doc` must carry the same `_id`. Does not sync.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::Document`] if `doc` is not a valid document,
    /// [`CatalogError::IdMismatch`] if its `_id` is not `id`,
    /// [`CatalogError::Validation`] against the model schema,
    /// [`CatalogError::NotFound`] if `id` does not exist, or a pager or tree
    /// error. Any error aborts the operation.
    pub fn replace(&mut self, model: &str, id: Uuid, doc: &[u8]) -> Result<(), CatalogError> {
        self.put_document(model, id, doc, true)
    }

    /// Shared by insert and replace: parse, check `_id`, validate, then `put`.
    /// The `put` tells whether the key existed. If that disagrees with
    /// `replace`, the error aborts the operation and undoes the write.
    fn put_document(
        &mut self,
        model: &str,
        id: Uuid,
        doc: &[u8],
        replace: bool,
    ) -> Result<(), CatalogError> {
        self.write_model(model, |p, m| {
            check_document(m.schema, id, doc)?;
            let existed = m.tree.put(p, id.as_bytes(), doc)?;
            match (existed, replace) {
                (true, false) => Err(CatalogError::DuplicateId),
                (false, true) => Err(CatalogError::NotFound),
                _ => Ok(()),
            }
        })
    }

    /// Runs `f` on the pager and the tree of `model`, as one pager operation
    /// (`Pager::atomic`). The catalog is read once, then `f` gets the model's
    /// tree and borrowed schema ([`ModelRef`]). Any error from `f` aborts the
    /// whole operation. Does not sync.
    ///
    /// This is the write hook of the query layer (ADR 0013): it lets a write
    /// loop use [`BTree::range`] and the pager directly, which
    /// [`Database::scan`] (`&self`) cannot.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::CorruptCatalog`] or a tree error (all converted into
    /// `E`), a pager error, or whatever `f` returns.
    pub(crate) fn write_model<R, E>(
        &mut self,
        model: &str,
        f: impl FnOnce(&mut Pager, ModelRef<'_>) -> Result<R, E>,
    ) -> Result<R, E>
    where
        E: From<CatalogError> + From<PagerError>,
    {
        let name = ModelName::parse(model).map_err(E::from)?;
        let catalog = self.catalog;
        self.engine.pager_mut().atomic(|p| {
            let mut buf = Vec::new();
            let descriptor = lookup(catalog, p, &name, &mut buf).map_err(E::from)?;
            let tree = BTree::open(p, descriptor.root)
                .map_err(CatalogError::from)
                .map_err(E::from)?;
            f(
                p,
                ModelRef {
                    tree,
                    schema: descriptor.schema,
                },
            )
        })
    }

    /// Copies the document stored under `id` in `model` into `out` (cleared
    /// first) and returns whether it exists.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::CorruptCatalog`], or a tree error.
    pub fn find(&self, model: &str, id: Uuid, out: &mut Vec<u8>) -> Result<bool, CatalogError> {
        let name = ModelName::parse(model)?;
        let pager = self.engine.pager();
        let root = lookup(self.catalog, pager, &name, out)?.root;
        out.clear();
        Ok(BTree::open(pager, root)?.get(pager, id.as_bytes(), out)?)
    }

    /// Deletes the document stored under `id` in `model`. Returns whether it
    /// existed. Does not sync.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::CorruptCatalog`], or a pager or tree error.
    pub fn delete(&mut self, model: &str, id: Uuid) -> Result<bool, CatalogError> {
        let name = ModelName::parse(model)?;
        let catalog = self.catalog;
        let pager = self.engine.pager_mut();
        let mut buf = Vec::new();
        let root = lookup(catalog, pager, &name, &mut buf)?.root;
        Ok(BTree::open(pager, root)?.delete(pager, id.as_bytes())?)
    }

    /// Opens a cursor over the documents of `model` between `lower` and
    /// `upper` (keys are the 16 bytes of the `_id`), in `dir` order. Values
    /// are the document bytes ([`EngineCursor::next_entry`]).
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::CorruptCatalog`], or a tree error.
    pub fn scan<'a>(
        &'a self,
        model: &str,
        lower: Bound<&'a [u8]>,
        upper: Bound<&'a [u8]>,
        dir: Direction,
    ) -> Result<BTreeScan<'a>, CatalogError> {
        let name = ModelName::parse(model)?;
        let mut buf = Vec::new();
        let root = lookup(self.catalog, self.engine.pager(), &name, &mut buf)?.root;
        let tree = self.engine.open_tree(root)?;
        Ok(self.engine.scan(tree, lower, upper, dir)?)
    }

    /// Calls `f` with every model, in name order. The name and descriptor
    /// borrow from buffers that are reused for the next model.
    ///
    /// # Errors
    ///
    /// [`CatalogError::CorruptCatalog`] for a key that is not a model name or
    /// a bad descriptor, whatever `f` returns, or a tree error.
    pub fn models(
        &self,
        mut f: impl FnMut(ModelName<'_>, Descriptor<'_>) -> Result<(), CatalogError>,
    ) -> Result<(), CatalogError> {
        let mut cursor = self.engine.scan(
            self.catalog,
            Bound::Unbounded,
            Bound::Unbounded,
            Direction::Forward,
        )?;
        let mut value = Vec::new();
        while let Some(key) = cursor.next_entry(Some(&mut value))? {
            let name = std::str::from_utf8(key)
                .ok()
                .and_then(|text| ModelName::parse(text).ok())
                .ok_or(CatalogError::CorruptCatalog(
                    "catalog key is not a model name",
                ))?;
            f(name, Descriptor::parse(&value)?)?;
        }

        Ok(())
    }

    /// Checks the catalog tree and every model tree, and that every page of
    /// the file is in exactly one of them or on the free list
    /// ([`verify_file`]).
    ///
    /// # Errors
    ///
    /// [`CatalogError::Engine`] for a violation, or the errors of
    /// [`Database::models`].
    pub fn verify(&self) -> Result<TreeStats, CatalogError> {
        let mut trees = vec![self.catalog];
        self.models(|_, descriptor| {
            trees.push(BTree::open(self.engine.pager(), descriptor.root)?);
            Ok(())
        })?;

        Ok(verify_file(self.engine.pager(), &trees)?)
    }

    /// The engine under the database.
    #[must_use]
    pub const fn engine(&self) -> &BTreeEngine {
        &self.engine
    }

    /// The engine under the database, mutably (for raw writes into model
    /// trees, the sync mode, or a checkpoint).
    pub const fn engine_mut(&mut self) -> &mut BTreeEngine {
        &mut self.engine
    }
}
