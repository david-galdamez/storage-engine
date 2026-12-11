use std::io::{BufRead, Write};
use std::ops::Bound;
use std::path::{Path, PathBuf};

use clap::Parser;

use storage_engine_rs::catalog::{CatalogError, Database};
use storage_engine_rs::document::json::{self, JsonMode};
use storage_engine_rs::document::{DocumentBuilder, DocumentError, DocumentRef, Uuid, Value};
use storage_engine_rs::query::{
    self, QueryError,
    exec::{self, FindOptions},
    filter::Filter,
    pipeline::Pipeline,
    projection::Projection,
    update::Update,
};
use storage_engine_rs::storage::{
    btree::error::BTreeError,
    engine::{Direction, EngineCursor},
    pager::{disk::PagerOptions, error::PagerError},
    wal::{log::wal_path, recovery::RecoveryReport},
};

use crate::cmd::commands;

/// Errors of the test REPL: bad input, I/O, and catalog or document failures.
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
    #[error("Catalog error: {0}")]
    Catalog(#[from] CatalogError),
    #[error("Engine error: {0}")]
    Engine(#[from] BTreeError),
    #[error("Document error: {0}")]
    Document(#[from] DocumentError),
    #[error("Query error: {0}")]
    Query(#[from] QueryError),
    #[error("database is in use by another process: {}", .0.display())]
    InUse(PathBuf),
    #[error("found {wal} without {db}: remove it to start a new database", wal = .wal.display(), db = .db.display())]
    StaleWal { db: PathBuf, wal: PathBuf },
}

type ReplResult<T> = Result<T, ReplError>;

/// Whether `error` is the pager's lock refusal, however it is wrapped.
const fn is_locked(error: &CatalogError) -> bool {
    matches!(error, CatalogError::Pager(PagerError::Locked))
}

/// Whether `error` says the open transaction is doomed, however it is wrapped:
/// directly from the pager (commit) or through the B+Tree (reads and writes).
const fn is_doomed(error: &ReplError) -> bool {
    const fn pager(e: &PagerError) -> bool {
        matches!(e, PagerError::TransactionAborted)
    }
    const fn engine(e: &BTreeError) -> bool {
        matches!(e, BTreeError::Pager(p) if pager(p))
    }
    const fn catalog(e: &CatalogError) -> bool {
        match e {
            CatalogError::Pager(p) => pager(p),
            CatalogError::Engine(b) => engine(b),
            _ => false,
        }
    }
    match error {
        ReplError::Pager(p) | ReplError::Query(QueryError::Pager(p)) => pager(p),
        ReplError::Engine(b) | ReplError::Query(QueryError::Engine(b)) => engine(b),
        ReplError::Catalog(c) | ReplError::Query(QueryError::Catalog(c)) => catalog(c),
        _ => false,
    }
}

/// Opens the database at `path`, creating it if it does not exist.
fn open_or_create(path: &Path) -> ReplResult<Database> {
    open_or_create_inner(path).map_err(|e| match e {
        ReplError::Catalog(ref c) if is_locked(c) => ReplError::InUse(path.to_path_buf()),
        e => e,
    })
}

fn open_or_create_inner(path: &Path) -> ReplResult<Database> {
    match Database::open(path) {
        Ok(db) => Ok(db),
        Err(CatalogError::Pager(PagerError::Io(e))) if e.kind() == std::io::ErrorKind::NotFound => {
            let wal = wal_path(path);
            if wal.exists() {
                return Err(ReplError::StaleWal {
                    db: path.to_path_buf(),
                    wal,
                });
            }
            Ok(Database::create(path, PagerOptions::default())?)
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
/// Returns an error if the file cannot be opened or created (a file written
/// before Phase 6 is refused with [`CatalogError::NoCatalog`]), or if stdin or
/// stdout fails. Errors of a single command are printed and the REPL goes on.
pub fn run(path: &Path) -> ReplResult<()> {
    let mut db = open_or_create(path)?;
    if let Some(message) = recovery_message(db.engine().pager().recovery_report(), &wal_path(path))
    {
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
        match response(line, &mut db, &mut out) {
            Ok(true) => break,
            Ok(false) => {}
            Err(ReplError::Parse(err)) => err.print()?,
            Err(err) => {
                writeln!(out, "{err}")?;
                if is_doomed(&err) {
                    writeln!(out, "the transaction is doomed: run `abort`")?;
                }
                out.flush()?;
            }
        }
    }
    if db.in_transaction() {
        // Dropping the pager aborts the transaction; nothing reached the WAL.
        let mut out = std::io::stdout().lock();
        writeln!(out, "transaction aborted")?;
        out.flush()?;
    }
    Ok(())
}

/// Splits the first whitespace-delimited word off `text`.
fn take_word(text: &str) -> Option<(&str, &str)> {
    let (word, rest) = text.trim_start().split_once(char::is_whitespace)?;
    Some((word, rest.trim()))
}

/// Strips the command word from `line`, if `line` is that command.
fn after_command<'l>(line: &'l str, command: &str) -> Option<&'l str> {
    line.strip_prefix(command)
        .filter(|r| r.starts_with(char::is_whitespace))
}

/// Splits `command <word> <json>` without shell quoting, so the JSON keeps
/// its spaces and quotes. Returns `None` if the line is not that command, has
/// no word, or the rest does not start with `{`; the caller then falls back
/// to the quoted syntax.
fn raw_args<'l>(line: &'l str, command: &str) -> Option<(&'l str, &'l str)> {
    raw_args_open(line, command, '{')
}

/// [`raw_args`] where the raw text starts with `open` (`[` for a pipeline).
fn raw_args_open<'l>(line: &'l str, command: &str, open: char) -> Option<(&'l str, &'l str)> {
    let (word, json) = take_word(after_command(line, command)?)?;
    json.starts_with(open).then_some((word, json))
}

/// Like [`raw_args`] for `command <word> <word> <json>`.
fn raw_args2<'l>(line: &'l str, command: &str) -> Option<(&'l str, &'l str, &'l str)> {
    let (first, rest) = take_word(after_command(line, command)?)?;
    let (second, json) = take_word(rest)?;
    json.starts_with('{').then_some((first, second, json))
}

const NO_WORDS: &[&str] = &[];

/// Splits up to two leading JSON objects off `text` (which starts with `{`),
/// so they keep their spaces. Returns them and the remaining text.
fn split_json(text: &str) -> ReplResult<([Option<&str>; 2], &str)> {
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<serde::de::IgnoredAny>();
    let mut found = [None; 2];
    let mut start = 0;
    for slot in &mut found {
        if !text
            .get(start..)
            .is_some_and(|t| t.trim_start().starts_with('{'))
        {
            break;
        }
        match stream.next() {
            Some(Ok(_)) => {
                let end = stream.byte_offset();
                *slot = text.get(start..end).map(str::trim);
                start = end;
            }
            Some(Err(e)) => return Err(ReplError::Input(format!("invalid JSON: {e}"))),
            None => break,
        }
    }
    Ok((found, text.get(start..).unwrap_or_default()))
}

/// Same split for words already cut by the shell-style syntax: leading words
/// that start with `{` are the JSON values.
fn leading_json<S: AsRef<str>>(args: &[S]) -> ([Option<&str>; 2], &[S]) {
    let n = args
        .iter()
        .take(2)
        .take_while(|a| a.as_ref().starts_with('{'))
        .count();
    let (json, words) = args.split_at(n);
    let mut found = [None; 2];
    for (slot, a) in found.iter_mut().zip(json) {
        *slot = Some(a.as_ref());
    }
    (found, words)
}

/// Runs `query`, `count` or `explain` on already split arguments.
fn run_query(
    command: &str,
    model: &str,
    json: [Option<&str>; 2],
    words: &[impl AsRef<str>],
    db: &Database,
    out: &mut impl Write,
) -> ReplResult<()> {
    let is_query = command == "query";
    if (!is_query && (json[1].is_some() || !words.is_empty()))
        || (command == "explain" && json[0].is_none())
    {
        return Err(ReplError::Input(format!("wrong arguments for {command}")));
    }
    let (mut filter_buf, mut proj_buf) = (Vec::new(), Vec::new());
    query::parse_json(json[0].unwrap_or("{}"), &mut filter_buf)?;
    let filter = Filter::new(DocumentRef::parse(&filter_buf)?.root())?;
    match command {
        "count" => writeln!(out, "{}", exec::count(db, model, &filter)?)?,
        "explain" => exec::explain(db, model, &filter, |p| writeln!(out, "{p}"))??,
        _ => {
            let projection = match json[1] {
                Some(text) => {
                    query::parse_json(text, &mut proj_buf)?;
                    Some(Projection::new(DocumentRef::parse(&proj_buf)?.root())?)
                }
                None => None,
            };
            let mut options = FindOptions {
                projection: projection.as_ref(),
                ..FindOptions::default()
            };
            let mut it = words.iter().map(AsRef::as_ref);
            while let Some(word) = it.next() {
                let mut number = || {
                    it.next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .ok_or_else(|| ReplError::Input(format!("{word} needs a number")))
                };
                match word {
                    "skip" => options.skip = number()?,
                    "limit" => options.limit = Some(number()?),
                    "reverse" => options.direction = Direction::Reverse,
                    other => return Err(ReplError::Input(format!("unknown option '{other}'"))),
                }
            }
            exec::find(db, model, &filter, options, |doc| {
                let io = |e| QueryError::Document(DocumentError::from(e));
                match doc.id() {
                    Some(id) => writeln!(out, "{id} : {doc}"),
                    None => writeln!(out, "{doc}"),
                }
                .map_err(io)?;
                Ok(std::ops::ControlFlow::Continue(()))
            })?;
        }
    }
    Ok(())
}

/// Runs `aggregate`: prints one extended-JSON line per output document, or
/// the plan of the head stage when `explain` is set.
fn run_aggregate(
    model: &str,
    pipeline: &str,
    explain: bool,
    db: &Database,
    out: &mut impl Write,
) -> ReplResult<()> {
    let mut buf = Vec::new();
    query::parse_pipeline(pipeline, &mut buf)?;
    let Some(Value::Array(stages)) = DocumentRef::parse(&buf)?.root().get("pipeline") else {
        return Err(ReplError::Input(String::from(
            "a pipeline must be an array",
        )));
    };
    let p = Pipeline::new(stages)?;
    if explain {
        query::explain_aggregate(db, model, &p, |plan| writeln!(out, "{plan}"))??;
        return Ok(());
    }
    query::aggregate(db, model, &p, |doc| {
        writeln!(out, "{doc}").map_err(|e| QueryError::Document(DocumentError::from(e)))?;
        Ok(std::ops::ControlFlow::Continue(()))
    })?;
    Ok(())
}

/// Splits the text after `aggregate <model>` into the pipeline and an
/// optional trailing `explain` word. A pipeline ends in `]`, so the word
/// cannot be part of it.
fn split_explain(rest: &str) -> (&str, bool) {
    let rest = rest.trim_end();
    match rest.strip_suffix("explain") {
        Some(head) if head.ends_with(char::is_whitespace) => (head.trim_end(), true),
        _ => (rest, false),
    }
}

/// Runs `update-many`, `update-one` or `delete-many` on already split
/// arguments. Updates need a filter and an update; `delete-many` only a filter.
fn run_write(
    command: &str,
    model: &str,
    json: [Option<&str>; 2],
    extra: usize,
    db: &mut Database,
    out: &mut impl Write,
) -> ReplResult<()> {
    let wrong = || ReplError::Input(format!("wrong arguments for {command}"));
    let (mut filter_buf, mut update_buf) = (Vec::new(), Vec::new());
    let filter_text = json[0].ok_or_else(wrong)?;
    if extra != 0 || (command == "delete-many") != json[1].is_none() {
        return Err(wrong());
    }
    query::parse_json(filter_text, &mut filter_buf)?;
    let filter = Filter::new(DocumentRef::parse(&filter_buf)?.root())?;
    if let Some(text) = json[1] {
        query::parse_json(text, &mut update_buf)?;
        let update = Update::new(DocumentRef::parse(&update_buf)?.root())?;
        let result = if command == "update-one" {
            exec::update_one(db, model, &filter, &update)?
        } else {
            exec::update_many(db, model, &filter, &update)?
        };
        writeln!(
            out,
            "matched={} modified={}",
            result.matched, result.modified
        )?;
    } else {
        writeln!(out, "deleted={}", exec::delete_many(db, model, &filter)?)?;
    }
    Ok(())
}

/// Runs `line` if it is a command with raw JSON arguments. Returns whether it did.
fn raw_response(line: &str, db: &mut Database, out: &mut impl Write) -> ReplResult<bool> {
    // Raw path: the JSON text is kept intact, unlike with shlex.
    if let Some((model, json)) = raw_args(line, "insert") {
        insert(model, json, db, out)?;
        return Ok(true);
    }
    if let Some((model, id, json)) = raw_args2(line, "replace") {
        replace(model, id, json, db, out)?;
        return Ok(true);
    }
    if let Some((name, schema)) = raw_args(line, "create-model") {
        db.create_model(name, Some(schema))?;
        writeln!(out, "OK")?;
        return Ok(true);
    }
    if let Some((model, rest)) = raw_args_open(line, "aggregate", '[') {
        let (pipeline, explain) = split_explain(rest);
        run_aggregate(model, pipeline, explain, db, out)?;
        return Ok(true);
    }
    for command in ["query", "count", "explain"] {
        if let Some((model, rest)) = raw_args(line, command) {
            let (json, tail) = split_json(rest)?;
            let words =
                shlex::split(tail).ok_or(ReplError::Input(String::from("Invalid quoting")))?;
            run_query(command, model, json, &words, db, out)?;
            return Ok(true);
        }
    }
    for command in ["update-many", "update-one", "delete-many"] {
        if let Some((model, rest)) = raw_args(line, command) {
            let (json, tail) = split_json(rest)?;
            let words =
                shlex::split(tail).ok_or(ReplError::Input(String::from("Invalid quoting")))?;
            run_write(command, model, json, words.len(), db, out)?;
            return Ok(true);
        }
    }
    Ok(false)
}

fn response(line: &str, db: &mut Database, out: &mut impl Write) -> ReplResult<bool> {
    if raw_response(line, db, out)? {
        return Ok(false);
    }
    let args = shlex::split(line).ok_or(ReplError::Input(String::from("Invalid quoting")))?;
    let cli = commands::Cmd::try_parse_from(args)?;
    match cli.command {
        commands::Command::CreateModel { name, schema } => {
            db.create_model(&name, schema.as_deref())?;
            writeln!(out, "OK")?;
        }
        commands::Command::DropModel { name } => {
            db.drop_model(&name)?;
            writeln!(out, "OK")?;
        }
        commands::Command::Models => {
            db.models(|name, descriptor| {
                match descriptor.schema {
                    Some(schema) => writeln!(out, "{name} {}", Value::Object(schema)),
                    None => writeln!(out, "{name}"),
                }
                .map_err(|e| CatalogError::Document(DocumentError::from(e)))
            })?;
        }
        commands::Command::Insert { model, json } => insert(&model, &json, db, out)?,
        commands::Command::Replace { model, id, json } => replace(&model, &id, &json, db, out)?,
        commands::Command::Find { model, id } => find(&model, &id, db, out)?,
        commands::Command::Delete { model, id } => delete(&model, &id, db, out)?,
        commands::Command::Scan { model } => scan(&model, db, out)?,
        commands::Command::Query { model, args } => {
            let (json, words) = leading_json(&args);
            run_query("query", &model, json, words, db, out)?;
        }
        commands::Command::Count { model, filter } => {
            run_query(
                "count",
                &model,
                [filter.as_deref(), None],
                NO_WORDS,
                db,
                out,
            )?;
        }
        commands::Command::Explain { model, filter } => {
            run_query("explain", &model, [Some(&filter), None], NO_WORDS, db, out)?;
        }
        commands::Command::Aggregate {
            model,
            pipeline,
            explain,
        } => match explain.as_deref() {
            None => run_aggregate(&model, &pipeline, false, db, out)?,
            Some("explain") => run_aggregate(&model, &pipeline, true, db, out)?,
            Some(_) => {
                return Err(ReplError::Input(String::from(
                    "wrong arguments for aggregate",
                )));
            }
        },
        commands::Command::UpdateMany {
            model,
            filter,
            update,
        } => run_write(
            "update-many",
            &model,
            [Some(&filter), Some(&update)],
            0,
            db,
            out,
        )?,
        commands::Command::UpdateOne {
            model,
            filter,
            update,
        } => run_write(
            "update-one",
            &model,
            [Some(&filter), Some(&update)],
            0,
            db,
            out,
        )?,
        commands::Command::DeleteMany { model, filter } => {
            run_write("delete-many", &model, [Some(&filter), None], 0, db, out)?;
        }
        cmd @ (commands::Command::CreateIndex { .. }
        | commands::Command::DropIndex { .. }
        | commands::Command::Indexes { .. }) => index_command(cmd, db, out)?,
        cmd @ (commands::Command::Begin | commands::Command::Commit | commands::Command::Abort) => {
            transaction_command(&cmd, db, out)?;
        }
        commands::Command::Verify => verify(db, out)?,
        commands::Command::Checkpoint => checkpoint(db, out)?,
        commands::Command::Stats => stats(db, out)?,
        commands::Command::Exit => {
            return Ok(true);
        }
    }

    Ok(false)
}

/// Prints the document `id` of `model`, or `(nil)`.
fn find(model: &str, id: &str, db: &Database, out: &mut impl Write) -> ReplResult<()> {
    let id: Uuid = id.parse()?;
    let mut buf = Vec::new();
    if db.find(model, id, &mut buf)? {
        writeln!(out, "{}", DocumentRef::parse(&buf)?)?;
    } else {
        writeln!(out, "(nil)")?;
    }
    Ok(())
}

/// Removes the document `id` of `model` and says whether it existed.
fn delete(model: &str, id: &str, db: &mut Database, out: &mut impl Write) -> ReplResult<()> {
    let id: Uuid = id.parse()?;
    let message = if db.delete(model, id)? {
        "(deleted)"
    } else {
        "(not found)"
    };
    writeln!(out, "{message}")?;
    Ok(())
}

/// Runs `begin`, `commit` or `abort`.
fn transaction_command(
    command: &commands::Command,
    db: &mut Database,
    out: &mut impl Write,
) -> ReplResult<()> {
    match command {
        commands::Command::Begin => db.begin()?,
        commands::Command::Commit => db.commit()?,
        commands::Command::Abort => db.abort()?,
        _ => return Err(ReplError::Input(String::from("not a transaction command"))),
    }
    writeln!(out, "OK")?;
    Ok(())
}

/// Runs `create-index`, `drop-index` or `indexes`.
fn index_command(
    command: commands::Command,
    db: &mut Database,
    out: &mut impl Write,
) -> ReplResult<()> {
    match command {
        commands::Command::CreateIndex {
            model,
            name,
            fields,
            unique,
        } => create_index(&model, &name, &fields, unique.as_deref(), db, out),
        commands::Command::DropIndex { model, name } => {
            db.drop_index(&model, &name)?;
            writeln!(out, "OK")?;
            Ok(())
        }
        commands::Command::Indexes { model } => {
            db.indexes(&model, |ix| {
                let fields = serde_json::to_string(&ix.fields().collect::<Vec<_>>())
                    .map_err(|e| CatalogError::Document(DocumentError::Json(e)))?;
                let kind = if ix.unique() { "unique" } else { "non-unique" };
                writeln!(out, "{} {fields} {kind}", ix.name())
                    .map_err(|e| CatalogError::Document(DocumentError::from(e)))
            })?;
            Ok(())
        }
        _ => Err(ReplError::Input(String::from("not an index command"))),
    }
}

/// Creates an index from a JSON array of paths and the optional word `unique`.
fn create_index(
    model: &str,
    name: &str,
    fields: &str,
    unique: Option<&str>,
    db: &mut Database,
    out: &mut impl Write,
) -> ReplResult<()> {
    let unique = match unique {
        None => false,
        Some("unique") => true,
        Some(other) => {
            return Err(ReplError::Input(format!(
                "unknown option '{other}', expected 'unique'"
            )));
        }
    };
    let paths: Vec<&str> = serde_json::from_str(fields).map_err(|e| {
        ReplError::Input(format!(
            "fields must be a JSON array of strings, like [\"a\",\"b.c\"]: {e}"
        ))
    })?;
    db.create_index(model, name, &paths, unique)?;
    writeln!(out, "OK")?;
    Ok(())
}

/// Writes every logged operation to the database file and empties the WAL.
fn checkpoint(db: &mut Database, out: &mut impl Write) -> ReplResult<()> {
    let before = db.engine().pager().wal().end();
    db.engine_mut().pager_mut().checkpoint()?;
    let after = db.engine().pager().wal().end();
    writeln!(out, "OK wal_bytes={before}->{after}")?;
    Ok(())
}

/// Prints the buffer pool counters.
fn stats(db: &Database, out: &mut impl Write) -> ReplResult<()> {
    let s = db.engine().pager().pool_stats()?;
    writeln!(
        out,
        "OK hits={} misses={} evictions={} write_backs={}",
        s.hits, s.misses, s.evictions, s.write_backs
    )?;
    Ok(())
}

/// Checks the catalog and every model tree and prints the totals.
fn verify(db: &Database, out: &mut impl Write) -> ReplResult<()> {
    let stats = db.verify()?;
    writeln!(
        out,
        "OK height={} entries={} node_pages={} overflow_pages={}",
        stats.height, stats.entries, stats.node_pages, stats.overflow_pages
    )?;
    Ok(())
}

/// Inserts `json` into `model` as a new document and prints its generated `_id`.
fn insert(model: &str, json: &str, db: &mut Database, out: &mut impl Write) -> ReplResult<()> {
    let id = Uuid::now_v7()?;
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id)?;
    json::parse_into_mode(json, &mut b, JsonMode::Extended)?;
    b.finish()?;
    db.insert(model, id, &buf)?;
    writeln!(out, "{id}")?;
    Ok(())
}

/// Replaces the document `id` of `model` with `json` (plus that `_id`).
///
/// shortcut: `_id` comes as an argument because JSON input has no `$uuid`
/// form (ADR 0009), so a JSON body cannot carry a uuid `_id`.
fn replace(
    model: &str,
    id: &str,
    json: &str,
    db: &mut Database,
    out: &mut impl Write,
) -> ReplResult<()> {
    let id: Uuid = id.parse()?;
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id)?;
    json::parse_into_mode(json, &mut b, JsonMode::Extended)?;
    b.finish()?;
    db.replace(model, id, &buf)?;
    writeln!(out, "OK")?;
    Ok(())
}

/// Prints every document of `model` in `_id` order.
fn scan(model: &str, db: &Database, out: &mut impl Write) -> ReplResult<()> {
    let mut cursor = db.scan(
        model,
        Bound::Unbounded,
        Bound::Unbounded,
        Direction::Forward,
    )?;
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

    fn open_temp() -> ReplResult<(tempfile::TempDir, Database)> {
        let dir = tempfile::tempdir()?;
        let db = open_or_create(&dir.path().join("t.db"))?;
        Ok((dir, db))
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

    fn run_line(line: &str, db: &mut Database) -> ReplResult<(bool, String)> {
        let mut out = Vec::new();
        let quit = response(line, db, &mut out)?;
        let text = String::from_utf8(out).map_err(|e| ReplError::Input(e.to_string()))?;
        Ok((quit, text))
    }

    fn inserted_id(line: &str, db: &mut Database) -> ReplResult<String> {
        Ok(run_line(line, db)?.1.trim().to_owned())
    }

    fn is_err<T>(r: &ReplResult<T>, f: impl Fn(&ReplError) -> bool) -> bool {
        r.as_ref().err().is_some_and(f)
    }

    #[test]
    fn insert_then_find() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        check_eq(&run_line("create-model users", &mut db)?.1, &"OK\n")?;
        let id = inserted_id("insert users '{\"a\":1}'", &mut db)?;
        check_eq(
            &run_line(&format!("find users {id}"), &mut db)?.1,
            &format!("{{\"_id\":{{\"$uuid\":\"{id}\"}},\"a\":1}}\n"),
        )?;
        Ok(())
    }

    #[test]
    fn insert_raw_json_with_spaces() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        run_line("create-model users", &mut db)?;
        let id = inserted_id("insert users { \"foo\" : \"a b\" }", &mut db)?;
        check_eq(
            &run_line(&format!("find users {id}"), &mut db)?.1,
            &format!("{{\"_id\":{{\"$uuid\":\"{id}\"}},\"foo\":\"a b\"}}\n"),
        )?;
        Ok(())
    }

    #[test]
    fn create_model_raw_schema_with_spaces() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        let schema = r#"{ "type" : "object", "required" : ["name"] }"#;
        run_line(&format!("create-model users {schema}"), &mut db)?;
        let listed = run_line("models", &mut db)?.1;
        check_eq(&listed.starts_with("users {"), &true)?;
        let r = run_line("insert users '{\"a\":1}'", &mut db);
        check_eq(
            &is_err(&r, |e| {
                matches!(e, ReplError::Catalog(CatalogError::Validation { .. }))
            }),
            &true,
        )?;
        run_line("insert users { \"name\" : \"ada\" }", &mut db)?;
        Ok(())
    }

    /// Model `m` with documents a=1..=4 (ids grow, so scan order is insertion order).
    fn seeded() -> ReplResult<(tempfile::TempDir, Database)> {
        let (dir, mut db) = open_temp()?;
        run_line("create-model m", &mut db)?;
        for a in 1..=4 {
            // UUID v7 has random low bits: two ids in the same millisecond
            // are not ordered, so wait for the clock to tick.
            std::thread::sleep(std::time::Duration::from_millis(2));
            run_line(
                &format!("insert m {{ \"a\" : {a}, \"b\" : \"x y\" }}"),
                &mut db,
            )?;
        }
        Ok((dir, db))
    }

    fn a_values(out: &str) -> Vec<&str> {
        out.lines()
            .filter_map(|l| l.split("\"a\":").nth(1)?.split(',').next())
            .collect()
    }

    #[test]
    fn aggregate_prints_one_json_line_per_document() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        let out = run_line(
            "aggregate m [ { \"$match\" : { \"a\" : { \"$gt\" : 1 } } }, { \"$sort\" : { \"a\" : -1 } }, { \"$project\" : { \"a\" : 1, \"_id\" : 0 } } ]",
            &mut db,
        )?
        .1;
        check_eq(&out, &"{\"a\":4}\n{\"a\":3}\n{\"a\":2}\n")?;
        let out = run_line(
            "aggregate m '[{\"$group\":{\"_id\":null,\"n\":{\"$count\":{}},\"s\":{\"$sum\":\"$a\"}}}]'",
            &mut db,
        )?
        .1;
        check_eq(&out.contains("\"n\":4"), &true)?;
        check_eq(&out.contains("\"s\":10"), &true)?;
        Ok(())
    }

    #[test]
    fn aggregate_explain_prints_the_head_plan() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        run_line("create-index m by_a '[\"a\"]'", &mut db)?;
        check_eq(
            &run_line("aggregate m [{\"$sort\":{\"a\":1}}] explain", &mut db)?
                .1
                .starts_with("IndexScan by_a "),
            &true,
        )?;
        check_eq(
            &run_line("aggregate m [{\"$limit\":1}] explain", &mut db)?.1,
            &"CollectionScan\n",
        )?;
        Ok(())
    }

    #[test]
    fn aggregate_rejects_bad_input() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        for line in [
            "aggregate m [{\"$bogus\":1}]",
            "aggregate m [",
            "aggregate m {\"a\":1}",
            "aggregate m '[]' nope",
            "aggregate nope []",
        ] {
            let r = run_line(line, &mut db);
            check_eq(&is_err(&r, |_| true), &true)?;
        }
        Ok(())
    }

    #[test]
    fn query_filter_with_spaces_and_projection() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        let out = run_line("query m { \"a\" : { \"$gt\" : 2 } }", &mut db)?.1;
        check_eq(&a_values(&out), &["3", "4"])?;
        let out = run_line("query m { \"a\" : 2 } { \"b\" : 1, \"_id\" : 0 }", &mut db)?.1;
        check_eq(&out, &"{\"b\":\"x y\"}\n")?;
        // Quoted syntax still works.
        let out = run_line("query m '{\"a\":4}' limit 5", &mut db)?.1;
        check_eq(&a_values(&out), &["4"])?;
        Ok(())
    }

    #[test]
    fn query_skip_limit_reverse() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        check_eq(
            &a_values(&run_line("query m", &mut db)?.1),
            &["1", "2", "3", "4"],
        )?;
        check_eq(
            &a_values(&run_line("query m skip 1 limit 2", &mut db)?.1),
            &["2", "3"],
        )?;
        check_eq(
            &a_values(&run_line("query m {} reverse limit 2", &mut db)?.1),
            &["4", "3"],
        )?;
        let r = run_line("query m limit", &mut db);
        check_eq(&is_err(&r, |e| matches!(e, ReplError::Input(_))), &true)?;
        let r = run_line("query m bogus", &mut db);
        check_eq(&is_err(&r, |e| matches!(e, ReplError::Input(_))), &true)?;
        Ok(())
    }

    #[test]
    fn query_matches_scan_format() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        check_eq(
            &run_line("query m", &mut db)?.1,
            &run_line("scan m", &mut db)?.1,
        )?;
        Ok(())
    }

    #[test]
    fn count_and_explain() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        check_eq(&run_line("count m", &mut db)?.1, &"4\n")?;
        check_eq(
            &run_line("count m { \"a\" : { \"$lte\" : 2 } }", &mut db)?.1,
            &"2\n",
        )?;
        let id = "00000000-0000-7000-8000-000000000000";
        let out = run_line(
            &format!("explain m {{ \"_id\" : {{ \"$uuid\" : \"{id}\" }} }}"),
            &mut db,
        )?
        .1;
        check_eq(&out, &format!("IdLookup {id}\n"))?;
        check_eq(
            &run_line("explain m { \"a\" : 1 }", &mut db)?.1,
            &"CollectionScan\n",
        )?;
        let r = run_line("explain m", &mut db);
        check_eq(&is_err(&r, |_| true), &true)?;
        Ok(())
    }

    #[test]
    fn update_many_with_spaces_and_date() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        let out = run_line(
            "update-many m { \"a\" : { \"$gt\" : 2 } } { \"$set\" : { \"d\" : { \"$date\" : 1700000000000 }, \"b\" : \"p q\" } }",
            &mut db,
        )?
        .1;
        check_eq(&out, &"matched=2 modified=2\n")?;
        check_eq(
            &run_line("count m { \"d\" : { \"$date\" : 1700000000000 } }", &mut db)?.1,
            &"2\n",
        )?;
        let out = run_line(
            "update-many m { \"a\" : 1 } { \"$set\" : { \"a\" : 1 } }",
            &mut db,
        )?
        .1;
        check_eq(&out, &"matched=1 modified=0\n")?;
        Ok(())
    }

    #[test]
    fn update_one_touches_first_match_only() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        let out = run_line(
            "update-one m { \"a\" : { \"$gt\" : 0 } } { \"$inc\" : { \"a\" : 10 } }",
            &mut db,
        )?
        .1;
        check_eq(&out, &"matched=1 modified=1\n")?;
        check_eq(&run_line("count m { \"a\" : 11 }", &mut db)?.1, &"1\n")?;
        Ok(())
    }

    #[test]
    fn update_quoted_syntax_works() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        let out = run_line("update-many m '{\"a\":1}' '{\"$set\":{\"a\":9}}'", &mut db)?.1;
        check_eq(&out, &"matched=1 modified=1\n")?;
        Ok(())
    }

    #[test]
    fn invalid_update_names_reason() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        let r = run_line(
            "update-many m { \"a\" : 1 } { \"$bogus\" : { \"a\" : 1 } }",
            &mut db,
        );
        check_eq(&is_err(&r, |e| matches!(e, ReplError::Query(_))), &true)?;
        let msg = r.err().map_or_else(String::new, |e| e.to_string());
        check_eq(&msg.starts_with("Query error: "), &true)?;
        check_eq(&msg.contains("bogus"), &true)?;
        Ok(())
    }

    #[test]
    fn write_commands_check_argument_count() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        for line in [
            "update-many m { \"a\" : 1 }",
            "update-one m { \"a\" : 1 }",
            "update-many m { \"a\" : 1 } { \"$set\" : { \"a\" : 2 } } { \"x\" : 1 }",
            "update-many m { \"a\" : 1 } { \"$set\" : { \"a\" : 2 } } extra",
            "delete-many m { \"a\" : 1 } { \"a\" : 2 }",
            "delete-many m { \"a\" : 1 } extra",
        ] {
            let r = run_line(line, &mut db);
            check_eq(&is_err(&r, |e| matches!(e, ReplError::Input(_))), &true)?;
        }
        check_eq(&run_line("count m", &mut db)?.1, &"4\n")?;
        Ok(())
    }

    #[test]
    fn delete_many_requires_a_filter() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        let r = run_line("delete-many m", &mut db);
        check_eq(&is_err(&r, |e| matches!(e, ReplError::Parse(_))), &true)?;
        check_eq(&run_line("count m", &mut db)?.1, &"4\n")?;
        Ok(())
    }

    #[test]
    fn delete_many_with_filter_and_with_empty_object() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        check_eq(
            &run_line("delete-many m { \"a\" : { \"$lte\" : 2 } }", &mut db)?.1,
            &"deleted=2\n",
        )?;
        check_eq(&run_line("count m", &mut db)?.1, &"2\n")?;
        check_eq(&run_line("delete-many m {}", &mut db)?.1, &"deleted=2\n")?;
        check_eq(&run_line("count m", &mut db)?.1, &"0\n")?;
        Ok(())
    }

    #[test]
    fn invalid_filter_names_path_and_reason() -> ReplResult<()> {
        let (_dir, mut db) = seeded()?;
        let r = run_line("query m { \"a\" : { \"$nope\" : 1 } }", &mut db);
        let msg = r.err().map_or_else(String::new, |e| e.to_string());
        check_eq(&msg.starts_with("Query error: Invalid filter at 'a"), &true)?;
        Ok(())
    }

    #[test]
    fn insert_date_is_stored_and_scan_output_can_be_inserted_again() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        run_line("create-model m", &mut db)?;
        let id = inserted_id(
            "insert m { \"d\" : { \"$date\" : 1700000000000 } }",
            &mut db,
        )?;
        let mut buf = Vec::new();
        check_eq(&db.find("m", id.parse()?, &mut buf)?, &true)?;
        let stored = DocumentRef::parse(&buf)?.root().get("d");
        check_eq(
            &matches!(stored, Some(Value::Datetime(1_700_000_000_000))),
            &true,
        )?;
        let shown = run_line(&format!("find m {id}"), &mut db)?.1;
        let body = shown
            .trim()
            .replacen(&format!("\"_id\":{{\"$uuid\":\"{id}\"}},"), "", 1);
        let again = inserted_id(&format!("insert m {body}"), &mut db)?;
        check_eq(
            &run_line("count m { \"d\" : { \"$date\" : 1700000000000 } }", &mut db)?.1,
            &"2\n",
        )?;
        check_eq(&again.len(), &36)?;
        Ok(())
    }

    #[test]
    fn models_lists_in_name_order() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        check_eq(&run_line("models", &mut db)?.1, &"")?;
        run_line("create-model b", &mut db)?;
        run_line("create-model a", &mut db)?;
        check_eq(&run_line("models", &mut db)?.1, &"a\nb\n")?;
        run_line("drop-model a", &mut db)?;
        check_eq(&run_line("models", &mut db)?.1, &"b\n")?;
        Ok(())
    }

    #[test]
    fn insert_with_user_id_fails() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        run_line("create-model m", &mut db)?;
        let r = run_line("insert m '{\"_id\":1}'", &mut db);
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
        let (_dir, mut db) = open_temp()?;
        run_line("create-model m", &mut db)?;
        for line in ["insert m '{'", "insert m '[1]'"] {
            let r = run_line(line, &mut db);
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
    fn unknown_model_is_catalog_error() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        let r = run_line("insert nope '{\"a\":1}'", &mut db);
        check_eq(
            &is_err(&r, |e| {
                matches!(e, ReplError::Catalog(CatalogError::ModelNotFound))
            }),
            &true,
        )?;
        let r = run_line("scan nope", &mut db);
        check_eq(
            &is_err(&r, |e| {
                matches!(e, ReplError::Catalog(CatalogError::ModelNotFound))
            }),
            &true,
        )?;
        Ok(())
    }

    #[test]
    fn find_unknown_and_malformed_id() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        run_line("create-model m", &mut db)?;
        check_eq(
            &run_line("find m 00000000-0000-7000-8000-000000000000", &mut db)?.1,
            &"(nil)\n",
        )?;
        let r = run_line("find m nope", &mut db);
        check_eq(
            &is_err(&r, |e| {
                matches!(e, ReplError::Document(DocumentError::BadUuid))
            }),
            &true,
        )?;
        Ok(())
    }

    #[test]
    fn replace_then_find() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        run_line("create-model m", &mut db)?;
        let id = inserted_id("insert m '{\"a\":1}'", &mut db)?;
        check_eq(
            &run_line(&format!("replace m {id} {{ \"a\" : 2 }}"), &mut db)?.1,
            &"OK\n",
        )?;
        check_eq(
            &run_line(&format!("find m {id}"), &mut db)?.1,
            &format!("{{\"_id\":{{\"$uuid\":\"{id}\"}},\"a\":2}}\n"),
        )?;
        let r = run_line(
            "replace m 00000000-0000-7000-8000-000000000000 '{\"a\":3}'",
            &mut db,
        );
        check_eq(
            &is_err(&r, |e| {
                matches!(e, ReplError::Catalog(CatalogError::NotFound))
            }),
            &true,
        )?;
        let r = run_line("replace m nope '{\"a\":3}'", &mut db);
        check_eq(
            &is_err(&r, |e| {
                matches!(e, ReplError::Document(DocumentError::BadUuid))
            }),
            &true,
        )?;
        Ok(())
    }

    #[test]
    fn delete_twice() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        run_line("create-model m", &mut db)?;
        let id = inserted_id("insert m '{\"a\":1}'", &mut db)?;
        check_eq(
            &run_line(&format!("delete m {id}"), &mut db)?.1,
            &"(deleted)\n",
        )?;
        check_eq(
            &run_line(&format!("delete m {id}"), &mut db)?.1,
            &"(not found)\n",
        )?;
        Ok(())
    }

    #[test]
    fn scan_prints_documents_in_id_order() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        run_line("create-model m", &mut db)?;
        let a = inserted_id("insert m '{\"a\":1}'", &mut db)?;
        // UUID v7 has random low bits: two ids in the same millisecond are
        // not ordered, so wait for the clock to tick (as `seeded` does).
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = inserted_id("insert m '{\"a\":2}'", &mut db)?;
        check_eq(
            &run_line("scan m", &mut db)?.1,
            &format!(
                "{a} : {{\"_id\":{{\"$uuid\":\"{a}\"}},\"a\":1}}\n\
                 {b} : {{\"_id\":{{\"$uuid\":\"{b}\"}},\"a\":2}}\n"
            ),
        )?;
        Ok(())
    }

    #[test]
    fn large_document_uses_overflow() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        run_line("create-model m", &mut db)?;
        let big = "x".repeat(10_000);
        let id = inserted_id(&format!("insert m '{{\"s\":\"{big}\"}}'"), &mut db)?;
        check_eq(
            &run_line(&format!("find m {id}"), &mut db)?.1.contains(&big),
            &true,
        )?;
        check_eq(
            &run_line("verify", &mut db)?.1.contains("overflow_pages=0"),
            &false,
        )?;
        Ok(())
    }

    #[test]
    fn missing_arguments_are_parse_errors() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        for line in [
            "create-model",
            "drop-model",
            "insert",
            "insert m",
            "replace",
            "replace m",
            "replace m 00000000-0000-7000-8000-000000000000",
            "find",
            "find m",
            "delete",
            "delete m",
            "scan",
        ] {
            let r = run_line(line, &mut db);
            check_eq(&is_err(&r, |e| matches!(e, ReplError::Parse(_))), &true)?;
        }
        Ok(())
    }

    #[test]
    fn removed_key_value_commands_are_parse_errors() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        for line in ["get a", "set a 1"] {
            let r = run_line(line, &mut db);
            check_eq(&is_err(&r, |e| matches!(e, ReplError::Parse(_))), &true)?;
        }
        Ok(())
    }

    #[test]
    fn exit_quits() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        check_eq(&run_line("exit", &mut db)?, &(true, String::new()))?;
        Ok(())
    }

    #[test]
    fn invalid_command_is_parse_error() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        let result = run_line("foo", &mut db);
        check_eq(&matches!(result, Err(ReplError::Parse(_))), &true)?;
        Ok(())
    }

    #[test]
    fn unclosed_quote_is_input_error() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        let result = run_line("find m \"abc", &mut db);
        check_eq(&matches!(result, Err(ReplError::Input(_))), &true)?;
        Ok(())
    }

    #[test]
    fn verify_reports_entries() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        // Only the catalog tree, with no models.
        check_eq(
            &run_line("verify", &mut db)?.1,
            &"OK height=1 entries=0 node_pages=1 overflow_pages=0\n",
        )?;
        run_line("create-model m", &mut db)?;
        run_line("insert m '{\"a\":1}'", &mut db)?;
        let text = run_line("verify", &mut db)?.1;
        // One catalog entry plus one document, in two node pages.
        check_eq(&text.contains("entries=2 node_pages=2 "), &true)?;
        Ok(())
    }

    #[test]
    fn data_persists_after_reopen() -> ReplResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("t.db");
        let mut db = open_or_create(&path)?;
        run_line("create-model m", &mut db)?;
        let id = inserted_id("insert m '{\"a\":1}'", &mut db)?;
        drop(db);
        let mut db = open_or_create(&path)?;
        check_eq(
            &run_line(&format!("find m {id}"), &mut db)?
                .1
                .contains("\"a\":1"),
            &true,
        )?;
        Ok(())
    }

    #[test]
    fn insert_does_not_checkpoint() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        run_line("create-model m", &mut db)?;
        check_eq(&(db.engine().pager().wal().end() > 32), &true)?;
        Ok(())
    }

    #[test]
    fn checkpoint_empties_wal() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        run_line("create-model m", &mut db)?;
        let id = inserted_id("insert m '{\"a\":1}'", &mut db)?;
        let before = db.engine().pager().wal().end();
        check_eq(
            &run_line("checkpoint", &mut db)?.1,
            &format!("OK wal_bytes={before}->32\n"),
        )?;
        check_eq(&db.engine().pager().wal().end(), &32)?;
        check_eq(
            &run_line(&format!("find m {id}"), &mut db)?
                .1
                .contains("\"a\":1"),
            &true,
        )?;
        Ok(())
    }

    #[test]
    fn checkpoint_on_empty_wal_is_noop() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        check_eq(
            &run_line("checkpoint", &mut db)?.1,
            &"OK wal_bytes=32->32\n",
        )?;
        Ok(())
    }

    #[test]
    fn stats_counts_pool_hits() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        run_line("create-model m", &mut db)?;
        let before = db.engine().pager().pool_stats()?;
        run_line("scan m", &mut db)?;
        let after = db.engine().pager().pool_stats()?;
        check_eq(&(after.hits > before.hits), &true)?;
        check_eq(
            &run_line("stats", &mut db)?.1,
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
        let mut db = open_or_create(&path)?;
        run_line("create-model m", &mut db)?;
        let id = inserted_id("insert m '{\"a\":1}'", &mut db)?;
        let copy_dir = tempfile::tempdir()?;
        let copy = copy_dir.path().join("c.db");
        std::fs::copy(&path, &copy)?;
        std::fs::copy(wal_path(&path), wal_path(&copy))?;
        drop(db);

        let mut db = open_or_create(&copy)?;
        check_eq(&db.engine().pager().recovery_report().records, &2)?;
        check_eq(
            &run_line(&format!("find m {id}"), &mut db)?
                .1
                .contains("\"a\":1"),
            &true,
        )?;
        check_eq(&run_line("verify", &mut db)?.1.starts_with("OK"), &true)?;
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

    #[test]
    fn pre_catalog_file_reports_no_catalog() -> ReplResult<()> {
        use storage_engine_rs::storage::btree::BTree;
        use storage_engine_rs::storage::pager::disk::Pager;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("old.db");
        let mut pager = Pager::create(&path, PagerOptions::default())?;
        BTree::create(&mut pager)?;
        pager.sync()?;
        drop(pager);

        let result = open_or_create(&path);
        check_eq(
            &matches!(result, Err(ReplError::Catalog(CatalogError::NoCatalog))),
            &true,
        )?;
        let message = result.err().map_or_else(String::new, |e| e.to_string());
        check_eq(&message.contains("start a new file"), &true)?;
        Ok(())
    }

    #[test]
    fn begin_commit_abort_print_ok() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        run_line("create-model m", &mut db)?;
        check_eq(&run_line("begin", &mut db)?.1, &"OK\n")?;
        check_eq(&db.in_transaction(), &true)?;
        check_eq(&run_line("commit", &mut db)?.1, &"OK\n")?;
        run_line("begin", &mut db)?;
        check_eq(&run_line("abort", &mut db)?.1, &"OK\n")?;
        check_eq(&db.in_transaction(), &false)?;
        Ok(())
    }

    #[test]
    fn transaction_state_errors() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        for line in ["commit", "abort"] {
            let r = run_line(line, &mut db);
            check_eq(
                &is_err(&r, |e| {
                    matches!(
                        e,
                        ReplError::Catalog(CatalogError::Pager(PagerError::NoTransaction))
                    )
                }),
                &true,
            )?;
        }
        run_line("begin", &mut db)?;
        let r = run_line("begin", &mut db);
        check_eq(
            &is_err(&r, |e| {
                matches!(
                    e,
                    ReplError::Catalog(CatalogError::Pager(PagerError::TransactionInProgress))
                )
            }),
            &true,
        )?;
        // A refused command is an error and the transaction stays open.
        let r = run_line("checkpoint", &mut db);
        check_eq(&r.is_err(), &true)?;
        check_eq(&db.in_transaction(), &true)?;
        Ok(())
    }

    #[test]
    fn abort_discards_and_commit_keeps() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        run_line("create-model m", &mut db)?;
        run_line("begin", &mut db)?;
        run_line("insert m '{\"a\":1}'", &mut db)?;
        run_line("abort", &mut db)?;
        check_eq(&run_line("count m", &mut db)?.1, &"0\n")?;
        run_line("begin", &mut db)?;
        run_line("insert m '{\"a\":1}'", &mut db)?;
        run_line("commit", &mut db)?;
        check_eq(&run_line("count m", &mut db)?.1, &"1\n")?;
        Ok(())
    }

    #[test]
    fn doomed_errors_are_detected_in_both_wrappings() -> ReplResult<()> {
        let (_dir, mut db) = open_temp()?;
        run_line("create-model u", &mut db)?;
        run_line("create-index u by_a '[\"a\"]' unique", &mut db)?;
        run_line("insert u '{\"a\":1}'", &mut db)?;
        run_line("begin", &mut db)?;
        run_line("insert u '{\"a\":2}'", &mut db)?;
        let r = run_line("insert u '{\"a\":1}'", &mut db);
        check_eq(&is_err(&r, |e| !is_doomed(e)), &true)?;
        // Reads go through the B+Tree: wrapped in `Engine`.
        let r = run_line("count u", &mut db);
        check_eq(&is_err(&r, is_doomed), &true)?;
        let r = run_line("find u 00000000-0000-7000-8000-000000000000", &mut db);
        check_eq(&is_err(&r, is_doomed), &true)?;
        // Commit of a doomed transaction: wrapped directly in `Pager`.
        let r = run_line("commit", &mut db);
        check_eq(&is_err(&r, is_doomed), &true)?;
        check_eq(&db.in_transaction(), &false)?;
        Ok(())
    }

    #[test]
    fn second_open_reports_in_use() -> ReplResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("t.db");
        let _db = open_or_create(&path)?;
        let r = open_or_create(&path);
        check_eq(&is_err(&r, |e| matches!(e, ReplError::InUse(_))), &true)?;
        let message = r.err().map_or_else(String::new, |e| e.to_string());
        check_eq(&message.contains("in use by another process"), &true)?;
        Ok(())
    }
}
