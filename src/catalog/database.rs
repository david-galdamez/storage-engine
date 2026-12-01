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
use crate::storage::btree::{BTree, BTreeEngine, TreeStats, verify_file};
use crate::storage::engine::{Direction, EngineCursor, StorageEngine};
use crate::storage::pager::disk::{Pager, PagerOptions};

/// A database file: the engine and the root of the catalog tree.
#[derive(Debug)]
pub struct Database {
    engine: BTreeEngine,
    catalog: BTree,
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
            descriptor::encode(tree.root(), schema_json, &mut buf)?;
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
