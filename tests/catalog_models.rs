//! Tests for `Database` and model creation (Phase 6, step 6; ADR 0010).
//! Page size is 512 bytes.

#[path = "support/db.rs"]
mod db;

use anyhow::{Context, ensure};
use db::{PAGE_SIZE, new_pager, page_size, temp_db};
use storage_engine_rs::catalog::{CatalogError, Database};
use storage_engine_rs::storage::btree::BTree;
use storage_engine_rs::storage::pager::disk::PagerOptions;
use storage_engine_rs::storage::pager::types::PageId;
use storage_engine_rs::storage::wal::log::SyncMode;

fn options() -> anyhow::Result<PagerOptions> {
    Ok(PagerOptions {
        page_size: page_size()?,
    })
}

fn new_db(path: &std::path::Path) -> anyhow::Result<Database> {
    let mut db = Database::create(path, options()?)?;
    db.engine_mut().pager_mut().set_sync_mode(SyncMode::Off);
    Ok(db)
}

/// (name, root, has schema) of every model, in listing order.
fn listing(db: &Database) -> anyhow::Result<Vec<(String, u32, bool)>> {
    let mut out = Vec::new();
    db.models(|name, d| {
        out.push((name.to_string(), d.root.get(), d.schema.is_some()));
        Ok(())
    })?;
    Ok(out)
}

#[test]
fn models_are_listed_in_name_order() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("users", Some(r#"{"required":["name"]}"#))?;
    db.create_model("Accounts", None)?;
    db.create_model("orders", None)?;

    let got = listing(&db)?;
    let names: Vec<&str> = got.iter().map(|(n, _, _)| n.as_str()).collect();
    ensure!(names == ["Accounts", "orders", "users"], "{names:?}");
    let schemas: Vec<bool> = got.iter().map(|(_, _, s)| *s).collect();
    ensure!(schemas == [false, false, true], "{schemas:?}");
    ensure!(got.iter().all(|(_, root, _)| *root > 1), "roots {got:?}");
    db.verify()?;
    Ok(())
}

#[test]
fn failed_creates_leave_no_trace() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    db.create_model("users", None)?;
    let pages = db.engine().pager().page_count();
    let wal = db.engine().pager().wal().end();

    let long = "a".repeat(65);
    let cases: [(&str, Option<&str>); 5] = [
        ("users", None),
        ("1bad", None),
        (&long, None),
        ("fresh", Some(r#"{"bogus":1}"#)),
        ("fresh", Some("{")),
    ];
    for (name, schema) in cases {
        ensure!(db.create_model(name, schema).is_err(), "{name} {schema:?}");
        ensure!(db.engine().pager().page_count() == pages, "pages, {name}");
        ensure!(db.engine().pager().wal().end() == wal, "wal, {name}");
    }
    ensure!(matches!(
        db.create_model("users", None),
        Err(CatalogError::ModelExists)
    ));
    ensure!(matches!(
        db.create_model("1bad", None),
        Err(CatalogError::InvalidName(_))
    ));
    ensure!(matches!(
        db.create_model("fresh", Some(r#"{"bogus":1}"#)),
        Err(CatalogError::InvalidSchema { .. })
    ));
    ensure!(matches!(
        db.create_model("fresh", Some("{")),
        Err(CatalogError::Document(_))
    ));
    ensure!(listing(&db)?.len() == 1);
    db.verify()?;
    Ok(())
}

#[test]
fn models_persist_across_reopen() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let before = {
        let mut db = new_db(&path)?;
        db.create_model("b", Some(r#"{"type":"object"}"#))?;
        db.create_model("a", None)?;
        listing(&db)?
    };
    let db = Database::open(&path)?;
    ensure!(listing(&db)? == before);
    ensure!(before.len() == 2);
    db.verify()?;
    Ok(())
}

#[test]
fn a_file_with_only_the_header_gets_a_catalog_at_page_1() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    drop(new_pager(&path)?);

    let db = Database::open(&path)?;
    ensure!(db.engine().pager().catalog_root() == Some(PageId::new(1)));
    ensure!(db.engine().pager().page_count() == 2);
    ensure!(listing(&db)?.is_empty());
    db.verify()?;
    Ok(())
}

#[test]
fn a_phase_5_file_has_no_catalog() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    {
        let mut pager = new_pager(&path)?;
        let tree = BTree::create(&mut pager)?;
        tree.put(&mut pager, b"k", b"v")?;
    }
    ensure!(matches!(
        Database::open(&path),
        Err(CatalogError::NoCatalog)
    ));
    Ok(())
}

#[test]
fn verify_accounts_for_every_page_after_the_catalog_splits() -> anyhow::Result<()> {
    let (_dir, path) = temp_db()?;
    let mut db = new_db(&path)?;
    for i in 0..60 {
        let schema = (i % 3 == 0).then_some(r#"{"required":["a","b","c"]}"#);
        db.create_model(&format!("model_{i:03}_{}", "x".repeat(40)), schema)?;
    }
    let stats = db.verify()?;
    ensure!(stats.height >= 2, "catalog did not split: {stats:?}");
    ensure!(listing(&db)?.len() == 60);

    // Grow one model tree through the engine until it splits too.
    let root = listing(&db)?.first().context("no models")?.1;
    let tree = db.engine().open_tree(PageId::new(root))?;
    for i in 0..200 {
        let key = format!("{i:05}").into_bytes();
        let value = vec![0u8; PAGE_SIZE / 8];
        tree.put(db.engine_mut().pager_mut(), &key, &value)?;
    }
    db.verify()?;
    Ok(())
}
