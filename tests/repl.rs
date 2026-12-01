//! Runs the REPL binary against a file and checks that data persists.

use std::io::{Read, Write};
use std::process::{Command, Stdio};

fn run_repl(db: &std::path::Path, input: impl AsRef<[u8]>) -> anyhow::Result<String> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_storage-engine-rs"))
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdin"))?
        .write_all(input.as_ref())?;
    let output = child.wait_with_output()?;
    anyhow::ensure!(
        output.status.success(),
        "repl exited with {}",
        output.status
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[test]
fn data_survives_restart_and_eof_ends_repl() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    run_repl(&db, "set a 1\nexit\n")?;
    // No `exit`: the process must end on EOF.
    let out = run_repl(&db, "get a\n")?;
    anyhow::ensure!(out.contains("$ 1\n"), "unexpected output: {out:?}");
    Ok(())
}

#[test]
fn killed_repl_recovers_on_next_start() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    let mut child = Command::new(env!("CARGO_BIN_EXE_storage-engine-rs"))
        .arg(&db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdin"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdout"))?;
    stdin.write_all(b"set a 1\nset b 2\n")?;
    stdin.flush()?;

    // Stdin stays open, so read until both replies arrived (prompts have no newline).
    let mut seen = String::new();
    let mut chunk = [0u8; 256];
    while seen.matches("OK\n").count() < 2 {
        let n = stdout.read(&mut chunk)?;
        anyhow::ensure!(n != 0, "repl closed stdout early: {seen:?}");
        seen.push_str(&String::from_utf8_lossy(chunk.get(..n).unwrap_or_default()));
    }
    child.kill()?;
    child.wait()?;
    drop(stdin);

    let wal_len = std::fs::metadata(storage_engine_rs::storage::wal::log::wal_path(&db))?.len();
    anyhow::ensure!(
        wal_len > 32,
        "wal should hold the operations, len {wal_len}"
    );

    let out = run_repl(&db, "get a\nget b\n")?;
    anyhow::ensure!(
        out.starts_with("recovered 2 operations"),
        "unexpected output: {out:?}"
    );
    anyhow::ensure!(out.contains("$ 1\n"), "missing a: {out:?}");
    anyhow::ensure!(out.contains("$ 2\n"), "missing b: {out:?}");
    Ok(())
}

#[test]
fn clean_exit_prints_no_recovery() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    run_repl(&db, "set a 1\nexit\n")?;
    let out = run_repl(&db, "get a\n")?;
    anyhow::ensure!(!out.contains("recovered"), "unexpected output: {out:?}");
    Ok(())
}

#[test]
fn inserted_document_survives_restart() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    let out = run_repl(&db, "insert '{\"name\":\"ada\"}'\nexit\n")?;
    // Output is "$ <uuid>\n"; the uuid is the 36-char token after the prompt.
    let id = out
        .lines()
        .flat_map(str::split_whitespace)
        .find(|t| t.len() == 36 && t.contains('-'))
        .ok_or_else(|| anyhow::anyhow!("no uuid in {out:?}"))?;
    let out = run_repl(&db, format!("find {id}\n"))?;
    anyhow::ensure!(
        out.contains("\"name\":\"ada\""),
        "unexpected output: {out:?}"
    );
    Ok(())
}

#[test]
fn invalid_utf8_line_is_an_error_not_fatal() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("repl.db");
    let out = run_repl(&db, b"set x \xa8\nset a 1\nget a\n")?;
    anyhow::ensure!(
        out.contains("not valid UTF-8"),
        "unexpected output: {out:?}"
    );
    anyhow::ensure!(out.contains("$ 1\n"), "repl did not go on: {out:?}");
    Ok(())
}
