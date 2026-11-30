//! Buffer pool behaviour seen through the pager (ADR 0007, step 2: write-through).

use std::{
    fs::OpenOptions,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};
use storage_engine_rs::storage::pager::{
    disk::{Pager, PagerOptions},
    error::PagerError,
    types::{PageId, PageSize},
};
use storage_engine_rs::storage::wal::log::SyncMode;

const PS: usize = 512;

fn open_pager(dir: &Path) -> Result<(Pager, PathBuf)> {
    let path = dir.join("p.db");
    let mut pager = Pager::create(
        &path,
        PagerOptions {
            page_size: PageSize::new(u32::try_from(PS)?)?,
        },
    )?;
    pager.set_sync_mode(SyncMode::Off);
    Ok((pager, path))
}

/// Allocates a page and writes `fill` bytes into it.
fn new_page(pager: &mut Pager, fill: u8) -> Result<PageId> {
    let id = pager.allocate_page()?;
    pager.write_page(id, &mut vec![fill; PS])?;
    Ok(id)
}

fn read(pager: &Pager, id: PageId) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; PS];
    pager.read_page(id, &mut buf)?;
    Ok(buf)
}

fn flip_byte(path: &Path, offset: u64) -> Result<()> {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut b = [0u8; 1];
    file.read_exact_at(&mut b, offset)?;
    b[0] ^= 0xFF;
    file.write_all_at(&b, offset)?;
    Ok(())
}

#[test]
fn a_cached_page_is_served_without_touching_the_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, path) = open_pager(dir.path())?;
    let id = new_page(&mut pager, 7)?;
    let before = read(&pager, id)?;
    flip_byte(&path, id.offset(pager.page_size()) + 300)?;
    ensure!(read(&pager, id)? == before, "hit must not read the file");
    Ok(())
}

#[test]
fn capacity_zero_reads_the_file_every_time() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, path) = open_pager(dir.path())?;
    pager.set_pool_capacity(0)?;
    let id = new_page(&mut pager, 7)?;
    read(&pager, id)?;
    flip_byte(&path, id.offset(pager.page_size()) + 300)?;
    ensure!(matches!(
        read(&pager, id),
        Err(e) if e.downcast_ref::<PagerError>().is_some_and(|p| matches!(p, PagerError::Corrupted { .. }))
    ));
    Ok(())
}

#[test]
fn set_pool_capacity_empties_the_pool() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, path) = open_pager(dir.path())?;
    let id = new_page(&mut pager, 7)?;
    read(&pager, id)?;
    flip_byte(&path, id.offset(pager.page_size()) + 300)?;
    pager.set_pool_capacity(8)?;
    ensure!(read(&pager, id).is_err(), "pool must be empty after resize");
    Ok(())
}

#[test]
fn a_read_after_commit_sees_the_new_bytes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, _) = open_pager(dir.path())?;
    let id = new_page(&mut pager, 1)?;
    read(&pager, id)?; // cached
    pager.write_page(id, &mut vec![2; PS])?;
    ensure!(read(&pager, id)?.get(100) == Some(&2));
    // Inside an operation the dirty map wins over the pool.
    let inside = pager.atomic(|p| -> Result<u8, PagerError> {
        p.write_page(id, &mut vec![3; PS])?;
        let mut buf = vec![0u8; PS];
        p.read_page(id, &mut buf)?;
        Ok(buf.get(100).copied().unwrap_or(0))
    })?;
    ensure!(inside == 3);
    ensure!(read(&pager, id)?.get(100) == Some(&3));
    Ok(())
}

#[test]
fn abort_leaves_the_cached_version() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, _) = open_pager(dir.path())?;
    let id = new_page(&mut pager, 1)?;
    read(&pager, id)?;
    let res: Result<(), PagerError> = pager.atomic(|p| {
        p.write_page(id, &mut vec![9; PS])?;
        Err(PagerError::NoActiveOperation)
    });
    ensure!(res.is_err());
    ensure!(read(&pager, id)?.get(100) == Some(&1));
    Ok(())
}

#[test]
fn a_tiny_pool_keeps_every_page_correct() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut pager, _) = open_pager(dir.path())?;
    pager.set_pool_capacity(2)?;
    let ids: Vec<(PageId, u8)> = (1..=10u8)
        .map(|n| new_page(&mut pager, n).map(|id| (id, n)))
        .collect::<Result<_>>()?;
    for _ in 0..2 {
        for (id, n) in &ids {
            ensure!(read(&pager, *id)?.get(100) == Some(n));
        }
    }
    Ok(())
}
