use std::io::{BufRead, Write};
use std::ops::Bound;
use std::path::{Path, PathBuf};

use clap::Parser;

use storage_engine_rs::document::{DocumentBuilder, DocumentError, DocumentRef, Uuid, json};
use storage_engine_rs::storage::{
    btree::{BTree, BTreeEngine, error::BTreeError, verify_file},
    engine::{Direction, EngineCursor, StorageEngine},
    pager::{
        disk::{Pager, PagerOptions},
        error::PagerError,
        types::PageId,
    },
    wal::{log::wal_path, recovery::RecoveryReport},
};

use crate::cmd::commands;

/// Errors of the test REPL: bad input, I/O, and pager or engine failures.
#[derive(thiserror::Error, Debug)]
pub enum ReplError {
    #[error("InputError: {0}")]
    Input(String),
    #[error("Parsing Error: {0}")]
    Parse(#[from] clap::Error),
    #[error("Io Error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Pager error: {0}")]
    Pager(#[from] PagerError),
    #[error("Engine error: {0}")]
    Engine(#[from] BTreeError),
    #[error("Document error: {0}")]
    Document(#[from] DocumentError),
    #[error("Not a REPL database: the tree root is not page 1")]
    NotAReplDatabase,
    #[error("found {wal} without {db}: remove it to start a new database", wal = .wal.display(), db = .db.display())]
    StaleWal { db: PathBuf, wal: PathBuf },
}

type ReplResult<T> = Result<T, ReplError>;

/// The REPL tree always lives at page 1: the first page allocated after the
/// file header.
const REPL_ROOT: PageId = PageId::new(1);

/// Opens the database at `path`, creating it if it does not exist.
fn open_or_create(path: &Path) -> ReplResult<(BTreeEngine, BTree)> {
    match Pager::open(path) {
        Ok(pager) => {
            let engine = BTreeEngine::new(pager);
            // shortcut: REPL tree is fixed at page 1, replace with a catalog lookup in Phase 6
            let tree = engine.open_tree(REPL_ROOT)?;
            Ok((engine, tree))
        }
        Err(PagerError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            let wal = wal_path(path);
            if wal.exists() {
                return Err(ReplError::StaleWal {
                    db: path.to_path_buf(),
                    wal,
                });
            }
            let mut pager = Pager::create(path, PagerOptions::default())?;
            let tree = BTree::create(&mut pager)?;
            if tree.root() != REPL_ROOT {
                return Err(ReplError::NotAReplDatabase);
            }
            pager.sync()?;
            Ok((BTreeEngine::new(pager), tree))
        }
        Err(e) => Err(e.into()),
    }
}

/// Line printed on open when recovery replayed WAL records; `None` when it replayed nothing.
fn recovery_message(report: RecoveryReport, wal: &Path) -> Option<String> {
    if report.records == 0 {
        return None;
    }
    let plural = |n: u64| if n == 1 { "" } else { "s" };
    Some(format!(
        "recovered {} operation{} ({} page{}) from {}",
        report.records,
        plural(report.records),
        report.pages,
        plural(report.pages),
        wal.display()
    ))
}

/// Opens or creates the database at `path` and runs the REPL until `exit`
/// or the end of input.
///
/// # Errors
///
/// Returns an error if the file cannot be opened or created, or if stdin or
/// stdout fails. Errors of a single command are printed and the REPL goes on.
pub fn run(path: &Path) -> ReplResult<()> {
    let (mut engine, tree) = open_or_create(path)?;
    if let Some(message) = recovery_message(engine.pager().recovery_report(), &wal_path(path)) {
        writeln!(std::io::stdout(), "{message}")?;
    }
    while let Some(line) = read_line()? {
        let line = match line {
            Ok(line) => line,
            Err(err) => {
                let mut out = std::io::stdout().lock();
                writeln!(out, "{err}")?;
                out.flush()?;
                continue;
            }
        };
        let line = line.trim();

        if line.is_empty() {
            continue;
        }

        let mut out = std::io::stdout().lock();
        match response(line, &mut engine, tree, &mut out) {
            Ok(true) => break,
            Ok(false) => {}
            Err(ReplError::Parse(err)) => err.print()?,
            Err(err) => {
                writeln!(out, "{err}")?;
                out.flush()?;
            }
        }
    }
    Ok(())
}

fn response(
    line: &str,
    engine: &mut BTreeEngine,
    tree: BTree,
    out: &mut impl Write,
) -> ReplResult<bool> {
    // Raw path: `insert { ... }` keeps the JSON text intact, unlike shlex.
    if let Some(rest) = line
        .strip_prefix("insert")
        .filter(|r| r.starts_with(char::is_whitespace))
        && rest.trim_start().starts_with('{')
    {
        insert(rest.trim(), engine, tree, out)?;
        return Ok(false);
    }
    let args = shlex::split(line).ok_or(ReplError::Input(String::from("Invalid quoting")))?;
    let cli = commands::Cmd::try_parse_from(args)?;
    match cli.command {
        commands::Command::Set { key, value } => {
            engine.put(tree, key.as_bytes(), value.as_bytes())?;
            writeln!(out, "OK")?;
        }
        commands::Command::Insert { json } => insert(&json, engine, tree, out)?,
        commands::Command::Find { id } => {
            let id: Uuid = id.parse()?;
            let mut buf = Vec::new();
            if engine.get(tree, id.as_bytes(), &mut buf)? {
                writeln!(out, "{}", DocumentRef::parse(&buf)?)?;
            } else {
                writeln!(out, "(nil)")?;
            }
        }
        commands::Command::Delete { key } => {
            let message = if engine.delete(tree, key.as_bytes())? {
                "(deleted)"
            } else {
                "(not found)"
            };
            writeln!(out, "{message}")?;
        }
        commands::Command::Get { key } => {
            let mut buf = Vec::new();
            if engine.get(tree, key.as_bytes(), &mut buf)? {
                writeln!(out, "{}", String::from_utf8_lossy(&buf))?;
            } else {
                writeln!(out, "(nil)")?;
            }
        }
        commands::Command::Scan => {
            let mut cursor =
                engine.scan(tree, Bound::Unbounded, Bound::Unbounded, Direction::Forward)?;
            let mut value = Vec::new();
            while let Some(key) = cursor.next_entry(Some(&mut value))? {
                if let Some((id, doc)) = as_document(key, &value) {
                    writeln!(out, "{id} : {doc}")?;
                } else {
                    writeln!(
                        out,
                        "{} : {}",
                        String::from_utf8_lossy(key),
                        String::from_utf8_lossy(&value)
                    )?;
                }
            }
        }
        commands::Command::Verify => {
            let stats = verify_file(engine.pager(), &[tree])?;
            writeln!(
                out,
                "OK height={} entries={} node_pages={} overflow_pages={}",
                stats.height, stats.entries, stats.node_pages, stats.overflow_pages
            )?;
        }
        commands::Command::Checkpoint => {
            let before = engine.pager().wal().end();
            engine.pager_mut().checkpoint()?;
            let after = engine.pager().wal().end();
            writeln!(out, "OK wal_bytes={before}->{after}")?;
        }
        commands::Command::Stats => {
            let s = engine.pager().pool_stats()?;
            writeln!(
                out,
                "OK hits={} misses={} evictions={} write_backs={}",
                s.hits, s.misses, s.evictions, s.write_backs
            )?;
        }
        commands::Command::Exit => {
            return Ok(true);
        }
    }

    Ok(false)
}

/// Inserts `json` as a new document and prints its generated `_id`.
fn insert(
    json: &str,
    engine: &mut BTreeEngine,
    tree: BTree,
    out: &mut impl Write,
) -> ReplResult<()> {
    let id = Uuid::now_v7()?;
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id)?;
    json::parse_into(json, &mut b)?;
    b.finish()?;
    engine.put(tree, id.as_bytes(), &buf)?;
    writeln!(out, "{id}")?;
    Ok(())
}

/// Views a 16-byte key with a valid document value as `(id, document)`.
fn as_document<'a>(key: &[u8], value: &'a [u8]) -> Option<(Uuid, DocumentRef<'a>)> {
    let id = Uuid::from_bytes(<[u8; 16]>::try_from(key).ok()?);
    Some((id, DocumentRef::parse(value).ok()?))
}

/// Reads one line from stdin. Returns `None` at end of input; a line that is
/// not valid UTF-8 comes back as an inner error so the REPL can go on.
fn read_line() -> ReplResult<Option<ReplResult<String>>> {
    write!(std::io::stdout(), "$ ")?;
    std::io::stdout().flush()?;
    let mut buffer = Vec::new();
    if std::io::stdin().lock().read_until(b'\n', &mut buffer)? == 0 {
        return Ok(None);
    }
    Ok(Some(String::from_utf8(buffer).map_err(|_| {
        ReplError::Input(String::from("line is not valid UTF-8"))
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_temp() -> ReplResult<(tempfile::TempDir, BTreeEngine, BTree)> {
        let dir = tempfile::tempdir()?;
        let (engine, tree) = open_or_create(&dir.path().join("t.db"))?;
        Ok((dir, engine, tree))
    }

    /// Clippy denies `assert!` in functions that return `Result`, so tests
    /// compare through this helper and propagate the failure with `?`.
    fn check_eq<L, R>(left: &L, right: &R) -> ReplResult<()>
    where
        L: PartialEq<R> + std::fmt::Debug + ?Sized,
        R: std::fmt::Debug + ?Sized,
    {
        if left == right {
            Ok(())
        } else {
            Err(ReplError::Input(format!("{left:?} != {right:?}")))
        }
    }

    fn run_line(line: &str, engine: &mut BTreeEngine, tree: BTree) -> ReplResult<(bool, String)> {
        let mut out = Vec::new();
        let quit = response(line, engine, tree, &mut out)?;
        let text = String::from_utf8(out).map_err(|e| ReplError::Input(e.to_string()))?;
        Ok((quit, text))
    }

    fn inserted_id(line: &str, engine: &mut BTreeEngine, tree: BTree) -> ReplResult<String> {
        Ok(run_line(line, engine, tree)?.1.trim().to_owned())
    }

    fn is_err<T>(r: &ReplResult<T>, f: impl Fn(&ReplError) -> bool) -> bool {
        r.as_ref().err().is_some_and(f)
    }

    #[test]
    fn insert_then_find() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        let id = inserted_id("insert '{\"a\":1}'", &mut engine, tree)?;
        check_eq(
            &run_line(&format!("find {id}"), &mut engine, tree)?.1,
            &format!("{{\"_id\":{{\"$uuid\":\"{id}\"}},\"a\":1}}\n"),
        )?;
        Ok(())
    }

    #[test]
    fn insert_unquoted_json() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        let id = inserted_id("insert { \"foo\" : \"a b\" }", &mut engine, tree)?;
        check_eq(
            &run_line(&format!("find {id}"), &mut engine, tree)?.1,
            &format!("{{\"_id\":{{\"$uuid\":\"{id}\"}},\"foo\":\"a b\"}}\n"),
        )?;
        Ok(())
    }

    #[test]
    fn insert_with_user_id_fails() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        let r = run_line("insert '{\"_id\":1}'", &mut engine, tree);
        check_eq(
            &is_err(&r, |e| {
                matches!(e, ReplError::Document(DocumentError::DuplicateKey))
            }),
            &true,
        )?;
        Ok(())
    }

    #[test]
    fn insert_bad_json_fails() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        for line in ["insert '{'", "insert '[1]'"] {
            let r = run_line(line, &mut engine, tree);
            check_eq(
                &is_err(&r, |e| {
                    matches!(e, ReplError::Document(DocumentError::Json(_)))
                }),
                &true,
            )?;
        }
        Ok(())
    }

    #[test]
    fn find_unknown_and_malformed_id() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        check_eq(
            &run_line(
                "find 00000000-0000-7000-8000-000000000000",
                &mut engine,
                tree,
            )?
            .1,
            &"(nil)\n",
        )?;
        let r = run_line("find nope", &mut engine, tree);
        check_eq(
            &is_err(&r, |e| {
                matches!(e, ReplError::Document(DocumentError::BadUuid))
            }),
            &true,
        )?;
        Ok(())
    }

    #[test]
    fn scan_prints_documents_as_json() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        run_line("set k v", &mut engine, tree)?;
        let id = inserted_id("insert '{\"a\":1}'", &mut engine, tree)?;
        let text = run_line("scan", &mut engine, tree)?.1;
        let doc = format!("{id} : {{\"_id\":{{\"$uuid\":\"{id}\"}},\"a\":1}}\n");
        check_eq(&text.contains("k : v\n"), &true)?;
        check_eq(&text.contains(&doc), &true)?;
        Ok(())
    }

    #[test]
    fn large_document_uses_overflow() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        let big = "x".repeat(10_000);
        let id = inserted_id(&format!("insert '{{\"s\":\"{big}\"}}'"), &mut engine, tree)?;
        let found = run_line(&format!("find {id}"), &mut engine, tree)?.1;
        check_eq(&found.contains(&big), &true)?;
        let v = run_line("verify", &mut engine, tree)?.1;
        check_eq(&v.contains("overflow_pages=0"), &false)?;
        Ok(())
    }

    #[test]
    fn get_missing_key_is_nil() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        check_eq(
            &run_line("get hola", &mut engine, tree)?,
            &(false, String::from("(nil)\n")),
        )?;
        Ok(())
    }

    #[test]
    fn set_then_get() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        check_eq(&run_line("set hola mundo", &mut engine, tree)?.1, &"OK\n")?;
        check_eq(&run_line("get hola", &mut engine, tree)?.1, &"mundo\n")?;
        Ok(())
    }

    #[test]
    fn quoted_key_with_space() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        run_line("set \"con espacio\" valor", &mut engine, tree)?;
        check_eq(
            &run_line("get \"con espacio\"", &mut engine, tree)?.1,
            &"valor\n",
        )?;
        Ok(())
    }

    #[test]
    fn delete_twice() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        run_line("set hola mundo", &mut engine, tree)?;
        check_eq(
            &run_line("delete hola", &mut engine, tree)?.1,
            &"(deleted)\n",
        )?;
        check_eq(
            &run_line("delete hola", &mut engine, tree)?.1,
            &"(not found)\n",
        )?;
        Ok(())
    }

    #[test]
    fn exit_quits() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        check_eq(
            &run_line("exit", &mut engine, tree)?,
            &(true, String::new()),
        )?;
        Ok(())
    }

    #[test]
    fn invalid_command_is_parse_error() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        let result = run_line("foo", &mut engine, tree);
        check_eq(&matches!(result, Err(ReplError::Parse(_))), &true)?;
        Ok(())
    }

    #[test]
    fn unclosed_quote_is_input_error() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        let result = run_line("get \"abc", &mut engine, tree);
        check_eq(&matches!(result, Err(ReplError::Input(_))), &true)?;
        Ok(())
    }

    #[test]
    fn scan_is_sorted() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        for line in ["set b 2", "set a 1", "set c 3"] {
            run_line(line, &mut engine, tree)?;
        }
        check_eq(
            &run_line("scan", &mut engine, tree)?.1,
            &"a : 1\nb : 2\nc : 3\n",
        )?;
        Ok(())
    }

    #[test]
    fn verify_reports_entries() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        check_eq(
            &run_line("verify", &mut engine, tree)?.1,
            &"OK height=1 entries=0 node_pages=1 overflow_pages=0\n",
        )?;
        for line in ["set a 1", "set b 2", "set c 3"] {
            run_line(line, &mut engine, tree)?;
        }
        check_eq(
            &run_line("verify", &mut engine, tree)?.1,
            &"OK height=1 entries=3 node_pages=1 overflow_pages=0\n",
        )?;
        Ok(())
    }

    #[test]
    fn verify_counts_overflow_pages() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        run_line(&format!("set big {}", "x".repeat(5000)), &mut engine, tree)?;
        let text = run_line("verify", &mut engine, tree)?.1;
        check_eq(&text.contains("entries=1 "), &true)?;
        check_eq(&text.contains("overflow_pages=0"), &false)?;
        Ok(())
    }

    #[test]
    fn data_persists_after_reopen() -> ReplResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("t.db");
        let (mut engine, tree) = open_or_create(&path)?;
        run_line("set hola mundo", &mut engine, tree)?;
        drop(engine);
        let (mut engine, tree) = open_or_create(&path)?;
        check_eq(&run_line("get hola", &mut engine, tree)?.1, &"mundo\n")?;
        Ok(())
    }

    #[test]
    fn key_too_large_is_engine_error() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        let line = format!("set {} v", "k".repeat(100_000));
        let result = run_line(&line, &mut engine, tree);
        check_eq(
            &matches!(
                result,
                Err(ReplError::Engine(BTreeError::KeyTooLarge { .. }))
            ),
            &true,
        )?;
        Ok(())
    }

    #[test]
    fn set_does_not_checkpoint() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        run_line("set a 1", &mut engine, tree)?;
        check_eq(&(engine.pager().wal().end() > 32), &true)?;
        Ok(())
    }

    #[test]
    fn checkpoint_empties_wal() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        run_line("set a 1", &mut engine, tree)?;
        let before = engine.pager().wal().end();
        check_eq(
            &run_line("checkpoint", &mut engine, tree)?.1,
            &format!("OK wal_bytes={before}->32\n"),
        )?;
        check_eq(&engine.pager().wal().end(), &32)?;
        check_eq(&run_line("get a", &mut engine, tree)?.1, &"1\n")?;
        Ok(())
    }

    #[test]
    fn checkpoint_on_empty_wal_is_noop() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        check_eq(
            &run_line("checkpoint", &mut engine, tree)?.1,
            &"OK wal_bytes=32->32\n",
        )?;
        Ok(())
    }

    #[test]
    fn stats_counts_pool_hits() -> ReplResult<()> {
        let (_dir, mut engine, tree) = open_temp()?;
        run_line("set a 1", &mut engine, tree)?;
        let before = engine.pager().pool_stats()?;
        run_line("get a", &mut engine, tree)?;
        let after = engine.pager().pool_stats()?;
        check_eq(&(after.hits > before.hits), &true)?;
        check_eq(
            &run_line("stats", &mut engine, tree)?.1,
            &format!(
                "OK hits={} misses={} evictions={} write_backs={}\n",
                after.hits, after.misses, after.evictions, after.write_backs
            ),
        )?;
        Ok(())
    }

    #[test]
    fn reopen_recovers_uncheckpointed_ops() -> ReplResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("t.db");
        let (mut engine, tree) = open_or_create(&path)?;
        run_line("set a 1", &mut engine, tree)?;
        run_line("set b 2", &mut engine, tree)?;
        let copy_dir = tempfile::tempdir()?;
        let copy = copy_dir.path().join("c.db");
        std::fs::copy(&path, &copy)?;
        std::fs::copy(wal_path(&path), wal_path(&copy))?;
        drop(engine);

        let (mut engine, tree) = open_or_create(&copy)?;
        check_eq(&engine.pager().recovery_report().records, &2)?;
        check_eq(&run_line("get b", &mut engine, tree)?.1, &"2\n")?;
        check_eq(
            &run_line("verify", &mut engine, tree)?.1.starts_with("OK"),
            &true,
        )?;
        Ok(())
    }

    #[test]
    fn recovery_message_wording() -> ReplResult<()> {
        let wal = Path::new("x.db-wal");
        check_eq(&recovery_message(RecoveryReport::default(), wal), &None)?;
        check_eq(
            &recovery_message(
                RecoveryReport {
                    records: 1,
                    pages: 1,
                },
                wal,
            ),
            &Some(String::from("recovered 1 operation (1 page) from x.db-wal")),
        )?;
        check_eq(
            &recovery_message(
                RecoveryReport {
                    records: 3,
                    pages: 5,
                },
                wal,
            ),
            &Some(String::from(
                "recovered 3 operations (5 pages) from x.db-wal",
            )),
        )?;
        Ok(())
    }

    #[test]
    fn stale_wal_without_db_is_reported() -> ReplResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("t.db");
        std::fs::write(wal_path(&path), b"junk")?;
        let result = open_or_create(&path);
        check_eq(&matches!(result, Err(ReplError::StaleWal { .. })), &true)?;
        Ok(())
    }
}
