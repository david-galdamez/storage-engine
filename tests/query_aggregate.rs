//! Tests for `aggregate` and `explain_aggregate`, streaming stages (phase 10,
//! step 3; ADR 0016). Page size is 512 bytes.

#[path = "support/db.rs"]
mod db;

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use anyhow::{Result, ensure};
use db::{new_pager, temp_db};
use storage_engine_rs::catalog::{CatalogError, Database};
use storage_engine_rs::document::{DocumentBuilder, DocumentRef, Uuid, Value, json};
use storage_engine_rs::query::pipeline::Pipeline;
use storage_engine_rs::query::{QueryError, aggregate, explain_aggregate, parse_pipeline};

const fn id(n: u8) -> Uuid {
    Uuid::from_bytes([n; 16])
}

fn doc(n: u8) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut b = DocumentBuilder::new(&mut buf);
    b.key("_id")?;
    b.uuid(id(n))?;
    json::parse_into(&format!(r#"{{"x":{},"y":{}}}"#, n % 5, n), &mut b)?;
    b.finish()?;
    Ok(buf)
}

/// A database with model `m` holding documents 1..=`n`.
fn filled(path: &std::path::Path, n: u8) -> Result<Database> {
    let mut db = Database::from_pager(new_pager(path)?)?;
    db.create_model("m", None)?;
    for k in 1..=n {
        db.insert("m", id(k), &doc(k)?)?;
    }
    Ok(db)
}

/// An output document: its `_id` byte (0 if absent) and its int64 fields.
struct Row {
    id: u8,
    ints: BTreeMap<String, i64>,
}

/// Runs `text` on `model` and returns the output documents.
fn run_on(db: &Database, model: &str, text: &str) -> Result<Vec<Row>> {
    let mut bytes = Vec::new();
    parse_pipeline(text, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    let mut out = Vec::new();
    let n = aggregate(db, model, &p, |doc| {
        out.push(Row {
            id: doc.id().map_or(0, |u| u.as_bytes()[0]),
            ints: doc
                .root()
                .iter()
                .filter_map(|(k, v)| match v {
                    Value::Int64(n) => Some((k.to_owned(), n)),
                    _ => None,
                })
                .collect(),
        });
        Ok(ControlFlow::Continue(()))
    })?;
    ensure!(n == u64::try_from(out.len())?, "return value != callbacks");
    Ok(out)
}

fn run(db: &Database, text: &str) -> Result<Vec<Row>> {
    run_on(db, "m", text)
}

/// The first byte of each `_id` (the `n` of `doc(n)`).
fn ids(docs: &[Row]) -> Vec<u8> {
    docs.iter().map(|r| r.id).collect()
}

/// The int64 field `name` of each document.
fn field(docs: &[Row], name: &str) -> Result<Vec<i64>> {
    docs.iter()
        .map(|r| {
            r.ints
                .get(name)
                .copied()
                .ok_or_else(|| anyhow::anyhow!("missing {name}"))
        })
        .collect()
}

fn plan_text(db: &Database, text: &str) -> Result<String> {
    let mut bytes = Vec::new();
    parse_pipeline(text, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    Ok(explain_aggregate(db, "m", &p, |plan| plan.to_string())?)
}

#[test]
fn empty_pipeline_returns_all_in_id_order() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    ensure!(ids(&run(&db, "[]")?) == (1..=12).collect::<Vec<u8>>());
    Ok(())
}

#[test]
fn match_filters() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    ensure!(ids(&run(&db, r#"[{"$match": {"x": 0}}]"#)?) == [5, 10]);
    ensure!(
        ids(&run(
            &db,
            r#"[{"$match": {"x": 0}}, {"$match": {"y": {"$gt": 5}}}]"#
        )?) == [10]
    );
    ensure!(run(&db, r#"[{"$match": {"x": 9}}]"#)?.is_empty());
    Ok(())
}

#[test]
fn project_skip_limit() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    let out = run(&db, r#"[{"$project": {"y": 1}}]"#)?;
    ensure!(out.len() == 12);
    for r in &out {
        ensure!(!r.ints.contains_key("x"));
    }
    ensure!(field(&out, "y")? == (1..=12).collect::<Vec<i64>>());
    ensure!(ids(&run(&db, r#"[{"$skip": 10}]"#)?) == [11, 12]);
    ensure!(run(&db, r#"[{"$skip": 12}]"#)?.is_empty());
    ensure!(ids(&run(&db, r#"[{"$limit": 3}]"#)?) == [1, 2, 3]);
    ensure!(ids(&run(&db, r#"[{"$skip": 2}, {"$limit": 3}]"#)?) == [3, 4, 5]);
    ensure!(ids(&run(&db, r#"[{"$limit": 3}, {"$skip": 2}]"#)?) == [3]);
    ensure!(
        ids(&run(
            &db,
            r#"[{"$match": {"x": {"$gt": 0}}}, {"$skip": 1}, {"$limit": 2}]"#
        )?) == [2, 3]
    );
    Ok(())
}

#[test]
fn count_stage() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    ensure!(field(&run(&db, r#"[{"$count": "n"}]"#)?, "n")? == [12]);
    ensure!(
        field(
            &run(&db, r#"[{"$match": {"x": 0}}, {"$count": "total"}]"#)?,
            "total"
        )? == [2]
    );
    // Nothing in, nothing out.
    ensure!(run(&db, r#"[{"$match": {"x": 9}}, {"$count": "n"}]"#)?.is_empty());
    ensure!(run(&db, r#"[{"$skip": 99}, {"$count": "n"}]"#)?.is_empty());
    Ok(())
}

#[test]
fn blocking_stage_after_a_break() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    // The $limit breaks the scan after 2 documents; $count still flushes.
    ensure!(field(&run(&db, r#"[{"$limit": 2}, {"$count": "n"}]"#)?, "n")? == [2]);
    // $count flushes one document into a $limit of 1.
    ensure!(field(&run(&db, r#"[{"$count": "n"}, {"$limit": 1}]"#)?, "n")? == [12]);
    // Two counts: the second counts the output of the first.
    ensure!(field(&run(&db, r#"[{"$count": "a"}, {"$count": "b"}]"#)?, "b")? == [1]);
    Ok(())
}

#[test]
fn callback_break_stops_and_is_not_called_again() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    let mut bytes = Vec::new();
    parse_pipeline(r#"[{"$count": "a"}, {"$count": "b"}]"#, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    let mut calls = 0;
    let n = aggregate(&db, "m", &p, |_| {
        calls += 1;
        Ok(ControlFlow::Break(()))
    })?;
    ensure!(n == 1 && calls == 1);

    // Break from the callback on a streaming pipeline stops after one call.
    parse_pipeline("[]", &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    let mut calls = 0;
    let n = aggregate(&db, "m", &p, |_| {
        calls += 1;
        Ok(ControlFlow::Break(()))
    })?;
    ensure!(n == 1 && calls == 1);
    Ok(())
}

#[test]
fn callback_error_is_returned() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 3)?;
    let mut bytes = Vec::new();
    parse_pipeline("[]", &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    let r = aggregate(&db, "m", &p, |_| Err(QueryError::ImmutableId));
    ensure!(matches!(r, Err(QueryError::ImmutableId)));
    Ok(())
}

/// A database with model `m` holding `{"_id": id(n), ...}` for each
/// `(n, json)` pair, in the given insert order.
fn with_docs(path: &std::path::Path, docs: &[(u8, &str)]) -> Result<Database> {
    let mut db = Database::from_pager(new_pager(path)?)?;
    db.create_model("m", None)?;
    for (n, text) in docs {
        let mut buf = Vec::new();
        let mut b = DocumentBuilder::new(&mut buf);
        b.key("_id")?;
        b.uuid(id(*n))?;
        json::parse_into(text, &mut b)?;
        b.finish()?;
        db.insert("m", id(*n), &buf)?;
    }
    Ok(db)
}

#[test]
fn sort_both_directions_is_stable() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    // x = n % 5; ties keep scan (_id) order in both directions.
    ensure!(ids(&run(&db, r#"[{"$sort": {"x": 1}}]"#)?) == [5, 10, 1, 6, 11, 2, 7, 12, 3, 8, 4, 9]);
    ensure!(
        ids(&run(&db, r#"[{"$sort": {"x": -1}}]"#)?) == [4, 9, 3, 8, 2, 7, 12, 1, 6, 11, 5, 10]
    );
    // All keys equal: the output is the scan order.
    ensure!(ids(&run(&db, r#"[{"$sort": {"nope": 1}}]"#)?) == (1..=12).collect::<Vec<u8>>());
    ensure!(ids(&run(&db, r#"[{"$sort": {"nope": -1}}]"#)?) == (1..=12).collect::<Vec<u8>>());
    Ok(())
}

#[test]
fn sort_several_keys_object_and_array_form() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    ensure!(
        ids(&run(&db, r#"[{"$sort": [{"x": 1}, {"y": -1}]}]"#)?)
            == [10, 5, 11, 6, 1, 12, 7, 2, 8, 3, 9, 4]
    );
    ensure!(
        ids(&run(&db, r#"[{"$sort": [{"x": -1}, {"y": 1}]}]"#)?)
            == [4, 9, 3, 8, 2, 7, 12, 1, 6, 11, 5, 10]
    );
    // The first key has priority over the second.
    ensure!(
        ids(&run(&db, r#"[{"$sort": [{"y": -1}, {"x": 1}]}]"#)?)
            == (1..=12).rev().collect::<Vec<u8>>()
    );
    // A one-key array equals the object form.
    ensure!(
        ids(&run(&db, r#"[{"$sort": [{"x": -1}]}]"#)?)
            == ids(&run(&db, r#"[{"$sort": {"x": -1}}]"#)?)
    );
    Ok(())
}

#[test]
fn sort_mixed_types_follow_the_type_order() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = with_docs(
        &path,
        &[
            (1, r#"{"v": "b"}"#),
            (2, r#"{"v": 3}"#),
            (3, r#"{"v": null}"#),
            (4, r"{}"),
            (5, r#"{"v": [1, 2]}"#),
            (6, r#"{"v": 1.5}"#),
            (7, r#"{"v": true}"#),
            (8, r#"{"v": {"a": 1}}"#),
            (9, r#"{"v": "a"}"#),
            (10, r#"{"v": [0]}"#),
        ],
    )?;
    // Null and missing are equal (scan order 3, 4), then numbers, strings,
    // objects, arrays (as whole values), bool.
    let want = [3, 4, 6, 2, 9, 1, 8, 10, 5, 7];
    ensure!(ids(&run(&db, r#"[{"$sort": {"v": 1}}]"#)?) == want);
    // Descending reverses the order, but equal keys keep scan order.
    let want_desc = [7, 5, 10, 8, 1, 9, 2, 6, 3, 4];
    ensure!(ids(&run(&db, r#"[{"$sort": {"v": -1}}]"#)?) == want_desc);
    Ok(())
}

#[test]
fn sort_matches_order_compare() -> Result<()> {
    use std::cmp::Ordering;
    use storage_engine_rs::document::order::compare;
    ensure!(compare(Value::Null, Value::Int64(0)) == Ordering::Less);
    ensure!(compare(Value::Int64(3), Value::Float64(1.5)) == Ordering::Greater);
    ensure!(compare(Value::Float64(1.5), Value::String("a")) == Ordering::Less);
    ensure!(compare(Value::Bool(true), Value::Null) == Ordering::Greater);
    Ok(())
}

#[test]
fn sort_nested_path() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = with_docs(
        &path,
        &[
            (1, r#"{"a": {"b": 5}}"#),
            (2, r#"{"a": {"b": 1}}"#),
            (3, r#"{"a": 7}"#),
            (4, r#"{"a": {"b": 3}}"#),
            (5, r#"{"a": {"b": 1}}"#),
        ],
    )?;
    ensure!(ids(&run(&db, r#"[{"$sort": {"a.b": 1}}]"#)?) == [3, 2, 5, 4, 1]);
    ensure!(ids(&run(&db, r#"[{"$sort": {"a.b": -1}}]"#)?) == [1, 4, 2, 5, 3]);
    Ok(())
}

#[test]
fn sort_with_limit_skip_count_and_project() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    // $limit after $sort cuts the sorted output.
    ensure!(ids(&run(&db, r#"[{"$sort": {"y": -1}}, {"$limit": 3}]"#)?) == [12, 11, 10]);
    ensure!(
        ids(&run(
            &db,
            r#"[{"$sort": {"y": -1}}, {"$skip": 2}, {"$limit": 2}]"#
        )?) == [10, 9]
    );
    // $limit before $sort cuts the input first.
    ensure!(ids(&run(&db, r#"[{"$limit": 3}, {"$sort": {"y": -1}}]"#)?) == [3, 2, 1]);
    ensure!(field(&run(&db, r#"[{"$sort": {"y": 1}}, {"$count": "n"}]"#)?, "n")? == [12]);
    // The $limit breaks downstream of the sort; $count still flushes.
    ensure!(
        field(
            &run(
                &db,
                r#"[{"$sort": {"y": 1}}, {"$limit": 2}, {"$count": "n"}]"#
            )?,
            "n"
        )? == [2]
    );
    // $project before and after $sort.
    let out = run(&db, r#"[{"$project": {"y": 1}}, {"$sort": {"y": -1}}]"#)?;
    ensure!(field(&out, "y")? == (1..=12).rev().collect::<Vec<i64>>());
    // Two sorts: the last one decides, and it is stable over the first.
    ensure!(
        ids(&run(&db, r#"[{"$sort": {"y": -1}}, {"$sort": {"x": 1}}]"#)?)
            == [10, 5, 11, 6, 1, 12, 7, 2, 8, 3, 9, 4]
    );
    // Empty input, empty output.
    ensure!(run(&db, r#"[{"$match": {"x": 9}}, {"$sort": {"y": 1}}]"#)?.is_empty());
    Ok(())
}

#[test]
fn sort_callback_break_stops_emitting() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 12)?;
    let mut bytes = Vec::new();
    parse_pipeline(r#"[{"$sort": {"y": -1}}]"#, &mut bytes)?;
    let d = DocumentRef::parse(&bytes)?;
    let Some(Value::Array(a)) = d.root().get("pipeline") else {
        anyhow::bail!("no pipeline");
    };
    let p = Pipeline::new(a)?;
    let mut calls = 0;
    let n = aggregate(&db, "m", &p, |_| {
        calls += 1;
        Ok(ControlFlow::Break(()))
    })?;
    ensure!(n == 1 && calls == 1);
    Ok(())
}

#[test]
fn sort_sees_open_transaction() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path, 3)?;
    db.begin()?;
    db.insert("m", id(9), &doc(9)?)?;
    ensure!(ids(&run(&db, r#"[{"$sort": {"y": -1}}]"#)?) == [9, 3, 2, 1]);
    db.abort()?;
    ensure!(ids(&run(&db, r#"[{"$sort": {"y": -1}}]"#)?) == [3, 2, 1]);
    Ok(())
}

#[test]
fn missing_model() -> Result<()> {
    let (_d, path) = temp_db()?;
    let db = filled(&path, 3)?;
    let r = run_on(&db, "nope", "[]");
    match r {
        Err(e) => ensure!(matches!(
            e.downcast::<QueryError>()?,
            QueryError::Catalog(CatalogError::ModelNotFound)
        )),
        Ok(_) => anyhow::bail!("expected ModelNotFound"),
    }
    Ok(())
}

#[test]
fn sees_open_transaction_and_not_an_aborted_one() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path, 3)?;
    db.begin()?;
    db.insert("m", id(9), &doc(9)?)?;
    ensure!(ids(&run(&db, "[]")?) == [1, 2, 3, 9]);
    ensure!(field(&run(&db, r#"[{"$count": "n"}]"#)?, "n")? == [4]);
    db.abort()?;
    ensure!(ids(&run(&db, "[]")?) == [1, 2, 3]);
    Ok(())
}

#[test]
fn doomed_transaction_fails() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path, 1)?;
    db.create_index("m", "by_y", &["y"], true)?;
    db.begin()?;
    // Same `y` as document 1: a duplicate key dooms the transaction.
    let mut dup = Vec::new();
    let mut b = DocumentBuilder::new(&mut dup);
    b.key("_id")?;
    b.uuid(id(2))?;
    json::parse_into(r#"{"x":1,"y":1}"#, &mut b)?;
    b.finish()?;
    ensure!(matches!(
        db.insert("m", id(2), &dup),
        Err(CatalogError::DuplicateKey)
    ));
    let r = run(&db, "[]");
    let Err(e) = r else {
        anyhow::bail!("expected an error");
    };
    ensure!(format!("{e}").contains("Transaction aborted"), "{e:?}");
    db.abort()?;
    ensure!(ids(&run(&db, "[]")?) == [1]);
    Ok(())
}

#[test]
fn head_match_uses_an_index() -> Result<()> {
    let (_d, path) = temp_db()?;
    let mut db = filled(&path, 12)?;
    let scan = plan_text(&db, r#"[{"$match": {"y": 7}}]"#)?;
    ensure!(scan == "CollectionScan", "{scan}");
    db.create_index("m", "by_y", &["y"], false)?;
    let text = plan_text(&db, r#"[{"$match": {"y": 7}}]"#)?;
    ensure!(text.starts_with("IndexScan by_y"), "{text}");
    ensure!(ids(&run(&db, r#"[{"$match": {"y": 7}}]"#)?) == [7]);
    // Only the head $match is planned.
    let later = plan_text(&db, r#"[{"$skip": 0}, {"$match": {"y": 7}}]"#)?;
    ensure!(later == "CollectionScan", "{later}");
    ensure!(ids(&run(&db, r#"[{"$skip": 0}, {"$match": {"y": 7}}]"#)?) == [7]);
    // The head $match runs on every candidate: an index range is not enough.
    let out = run(&db, r#"[{"$match": {"y": {"$gt": 5}, "x": 0}}]"#)?;
    ensure!(ids(&out) == [10]);
    // `_id` plans.
    let by_id = plan_text(
        &db,
        &format!(r#"[{{"$match": {{"_id": {{"$uuid": "{}"}}}}}}]"#, id(3)),
    )?;
    ensure!(by_id.starts_with("IdLookup"), "{by_id}");
    Ok(())
}
