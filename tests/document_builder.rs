//! Tests for `document::builder` (phase 5, step 3): golden bytes, a model
//! round trip through `DocumentRef::parse`, misuse errors and limits.

use std::collections::BTreeMap;

use anyhow::{Context, ensure};
use proptest::prelude::*;
use storage_engine_rs::document::{
    DocumentBuilder, DocumentError, DocumentRef, MAX_DEPTH, MAX_DOCUMENT_SIZE, Uuid, Value,
};

fn fail(e: impl std::fmt::Display) -> TestCaseError {
    TestCaseError::fail(e.to_string())
}

/// ADR 0008 `{"a": 1}`, the same 33 bytes as the reader fixture.
fn a_is_1() -> Vec<u8> {
    let mut v = vec![1, 0x20, 0, 0, 0, 1, 0, 0, 0, 2, 1, 0];
    v.extend(23u32.to_le_bytes());
    v.extend(24u32.to_le_bytes());
    v.extend(8u32.to_le_bytes());
    v.push(b'a');
    v.extend(1i64.to_le_bytes());
    v
}

#[test]
fn golden_simple() -> anyhow::Result<()> {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("a")?;
    b.int64(1)?;
    ensure!(b.finish()? == 33);
    ensure!(out == a_is_1());
    Ok(())
}

#[test]
fn golden_nested() -> anyhow::Result<()> {
    // {"o": {"x": true}}: inner container 25 bytes, outer 49.
    let mut want = vec![1, 49, 0, 0, 0, 1, 0, 0, 0, 7, 1, 0];
    want.extend(23u32.to_le_bytes());
    want.extend(24u32.to_le_bytes());
    want.extend(25u32.to_le_bytes());
    want.push(b'o');
    want.extend([25, 0, 0, 0, 1, 0, 0, 0, 1, 1, 0]);
    want.extend(23u32.to_le_bytes());
    want.extend(24u32.to_le_bytes());
    want.extend(1u32.to_le_bytes());
    want.extend([b'x', 1]);
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("o")?;
    b.begin_object()?;
    b.key("x")?;
    b.bool(true)?;
    b.end()?;
    b.finish()?;
    ensure!(out == want);
    DocumentRef::parse(&out)?;
    Ok(())
}

#[test]
fn appends_after_existing_bytes() -> anyhow::Result<()> {
    let mut out = vec![9, 9, 9];
    let mut b = DocumentBuilder::new(&mut out);
    b.key("a")?;
    b.int64(1)?;
    ensure!(b.finish()? == 33);
    ensure!(out.get(..3) == Some(&[9u8, 9, 9][..]));
    ensure!(out.get(3..) == Some(a_is_1().as_slice()));
    Ok(())
}

#[test]
fn empty_document_and_unsorted_keys() -> anyhow::Result<()> {
    let mut out = Vec::new();
    DocumentBuilder::new(&mut out).finish()?;
    ensure!(DocumentRef::parse(&out)?.root().is_empty());

    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    for k in ["b", "c", "a"] {
        b.key(k)?;
        b.null()?;
    }
    b.finish()?;
    let keys: Vec<&str> = DocumentRef::parse(&out)?
        .root()
        .iter()
        .map(|(k, _)| k)
        .collect();
    ensure!(keys == ["a", "b", "c"]);
    Ok(())
}

// ---- model round trip ----

#[derive(Debug, Clone)]
enum Model {
    Null,
    Bool(bool),
    Int64(i64),
    Float64(u64), // bits, so NaN payloads survive
    String(String),
    Binary(Vec<u8>),
    Uuid([u8; 16]),
    Datetime(i64),
    Array(Vec<Self>),
    /// Unique keys, in the (shuffled) order they are fed to the builder.
    Object(Vec<(String, Self)>),
}

fn model() -> impl Strategy<Value = Model> {
    let leaf = prop_oneof![
        Just(Model::Null),
        any::<bool>().prop_map(Model::Bool),
        any::<i64>().prop_map(Model::Int64),
        any::<u64>().prop_map(Model::Float64),
        ".{0,12}".prop_map(Model::String),
        prop::collection::vec(any::<u8>(), 0..16).prop_map(Model::Binary),
        any::<[u8; 16]>().prop_map(Model::Uuid),
        any::<i64>().prop_map(Model::Datetime),
    ];
    leaf.prop_recursive(4, 48, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Model::Array),
            prop::collection::btree_map(".{0,6}", inner, 0..6)
                .prop_map(|m| m.into_iter().collect::<Vec<_>>())
                .prop_shuffle()
                .prop_map(Model::Object),
        ]
    })
}

fn feed(b: &mut DocumentBuilder<'_>, m: &Model) -> Result<(), DocumentError> {
    match m {
        Model::Null => b.null(),
        Model::Bool(v) => b.bool(*v),
        Model::Int64(v) => b.int64(*v),
        Model::Float64(bits) => b.float64(f64::from_bits(*bits)),
        Model::String(s) => b.string(s),
        Model::Binary(v) => b.binary(v),
        Model::Uuid(u) => b.uuid(Uuid::from_bytes(*u)),
        Model::Datetime(v) => b.datetime(*v),
        Model::Array(items) => {
            b.begin_array()?;
            for i in items {
                feed(b, i)?;
            }
            b.end()
        }
        Model::Object(members) => {
            b.begin_object()?;
            feed_members(b, members)?;
            b.end()
        }
    }
}

fn feed_members(
    b: &mut DocumentBuilder<'_>,
    members: &[(String, Model)],
) -> Result<(), DocumentError> {
    for (k, v) in members {
        b.key(k)?;
        feed(b, v)?;
    }
    Ok(())
}

fn same(m: &Model, v: Value<'_>) -> anyhow::Result<()> {
    match (m, v) {
        (Model::Null, Value::Null) => {}
        (Model::Bool(a), Value::Bool(b)) => ensure!(*a == b),
        (Model::Int64(a), Value::Int64(b)) | (Model::Datetime(a), Value::Datetime(b)) => {
            ensure!(*a == b);
        }
        (Model::Float64(a), Value::Float64(b)) => ensure!(*a == b.to_bits()),
        (Model::String(a), Value::String(b)) => ensure!(a == b),
        (Model::Binary(a), Value::Binary(b)) => ensure!(a.as_slice() == b),
        (Model::Uuid(a), Value::Uuid(b)) => ensure!(a == b.as_bytes()),
        (Model::Array(items), Value::Array(arr)) => {
            ensure!(items.len() == arr.len());
            for (i, item) in items.iter().enumerate() {
                same(item, arr.get(i).context("missing element")?)?;
            }
        }
        (Model::Object(members), Value::Object(obj)) => same_members(members, &obj)?,
        _ => anyhow::bail!("type mismatch: {m:?}"),
    }
    Ok(())
}

fn same_members(
    members: &[(String, Model)],
    obj: &storage_engine_rs::document::ObjectRef<'_>,
) -> anyhow::Result<()> {
    ensure!(members.len() == obj.len());
    for (k, v) in members {
        same(v, obj.get(k).context("missing key")?)?;
    }
    Ok(())
}

proptest! {
    #[test]
    fn model_round_trip(members in prop::collection::btree_map(".{0,6}", model(), 0..6)
        .prop_map(|m| m.into_iter().collect::<Vec<_>>())
        .prop_shuffle())
    {
        let mut out = Vec::new();
        let mut b = DocumentBuilder::new(&mut out);
        feed_members(&mut b, &members).map_err(fail)?;
        let n = b.finish().map_err(fail)?;
        prop_assert!(n == out.len());
        let doc = DocumentRef::parse(&out).map_err(fail)?;
        same_members(&members, &doc.root()).map_err(fail)?;
        // Same tree through a BTreeMap must give the same sorted keys.
        let sorted: BTreeMap<_, _> = members.iter().map(|(k, _)| k.as_str()).zip(0..).collect();
        let keys: Vec<&str> = doc.root().iter().map(|(k, _)| k).collect();
        prop_assert!(keys == sorted.keys().copied().collect::<Vec<_>>());
    }
}

// ---- misuse and limits ----

fn builder_err(r: Result<impl std::fmt::Debug, DocumentError>) -> anyhow::Result<()> {
    match r {
        Err(DocumentError::Builder(_)) => Ok(()),
        other => anyhow::bail!("expected Builder error, got {other:?}"),
    }
}

#[test]
fn misuse_errors() -> anyhow::Result<()> {
    let mut out = Vec::new();
    builder_err(DocumentBuilder::new(&mut out).int64(1))?; // value without key
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("a")?;
    builder_err(b.key("b"))?; // two keys in a row
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("a")?;
    builder_err(b.end())?; // pending key
    let mut out = Vec::new();
    builder_err(DocumentBuilder::new(&mut out).end())?; // root via end
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("a")?;
    b.begin_array()?;
    builder_err(b.key("k"))?; // key in an array
    builder_err(b.finish())?; // open container
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("a")?;
    builder_err(b.finish())?; // pending key
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    builder_err(b.key(&"k".repeat(usize::from(u16::MAX).saturating_add(1))))?;
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key(&"k".repeat(usize::from(u16::MAX)))?; // exactly the limit
    b.null()?;
    b.finish()?;
    DocumentRef::parse(&out)?;
    Ok(())
}

#[test]
fn duplicate_key() -> anyhow::Result<()> {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    for _ in 0..2 {
        b.key("a")?;
        b.null()?;
    }
    ensure!(matches!(b.finish(), Err(DocumentError::DuplicateKey)));
    // The same key in different objects is fine.
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("a")?;
    b.begin_object()?;
    b.key("a")?;
    b.null()?;
    b.end()?;
    b.finish()?;
    DocumentRef::parse(&out)?;
    Ok(())
}

/// Nests `levels` containers inside the root, closing them all.
fn nest(levels: usize, array: bool) -> Result<Vec<u8>, DocumentError> {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    for i in 0..levels {
        if array && i > 0 {
            b.begin_array()?;
        } else {
            b.key("k")?;
            if array {
                b.begin_array()?;
            } else {
                b.begin_object()?;
            }
        }
    }
    for _ in 0..levels {
        b.end()?;
    }
    b.finish()?;
    Ok(out)
}

#[test]
fn depth_limit() -> anyhow::Result<()> {
    // The root is depth 1, so MAX_DEPTH - 1 nested containers still fit.
    let ok = nest(MAX_DEPTH.saturating_sub(1), false)?;
    DocumentRef::parse(&ok)?;
    ensure!(matches!(
        nest(MAX_DEPTH, false),
        Err(DocumentError::TooDeep)
    ));
    let ok = nest(MAX_DEPTH.saturating_sub(1), true)?;
    DocumentRef::parse(&ok)?;
    ensure!(matches!(nest(MAX_DEPTH, true), Err(DocumentError::TooDeep)));
    Ok(())
}

#[test]
fn size_limit() -> anyhow::Result<()> {
    // Root header + version = 9; table 15 + key 1 = 16 added on finish.
    let fits = MAX_DOCUMENT_SIZE.saturating_sub(9 + 16);
    let blob = vec![0u8; fits];
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("b")?;
    b.binary(&blob)?;
    ensure!(b.finish()? == MAX_DOCUMENT_SIZE);
    DocumentRef::parse(&out)?;

    // The value fits, the table pushed in by `finish` does not.
    let blob = vec![0u8; fits.saturating_add(1)];
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("b")?;
    b.binary(&blob)?;
    ensure!(matches!(b.finish(), Err(DocumentError::TooLarge)));

    // The value itself does not fit.
    let blob = vec![0u8; MAX_DOCUMENT_SIZE];
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    b.key("b")?;
    ensure!(matches!(b.binary(&blob), Err(DocumentError::TooLarge)));
    Ok(())
}

#[test]
fn calls_after_error_do_not_panic() {
    let mut out = Vec::new();
    let mut b = DocumentBuilder::new(&mut out);
    let _ = b.end();
    let _ = b.int64(1);
    let _ = b.key("a");
    let _ = b.end();
    let _ = b.begin_array();
    let _ = b.end();
    let _ = b.end();
    let _ = b.finish();
}
