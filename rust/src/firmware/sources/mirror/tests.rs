use super::*;
use crate::firmware::sources::{Sha256, hex_digest, tests::open};
use axum::{Json, Router, response::Redirect, routing::get};
use serde_json::{Value, json};
use sha2::Digest;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn entry() -> Value {
    json!({"vendor":"cambium","family":"epmp","version":"4.6","filename":"ePMP-AC-4.6.img",
        "sha256":hex_digest(Sha256::new_with_prefix(b"abc"))})
}

#[test]
fn only_private_ipv4_allows_plain_http() {
    for ip in ["10.0.0.4", "172.16.0.1", "192.168.1.1"] {
        assert!(permitted(ip.parse().unwrap(), false));
    }
    for ip in [
        "127.0.0.1",
        "::1",
        "169.254.169.254",
        "0.0.0.0",
        "::ffff:127.0.0.1",
    ] {
        assert!(!permitted(ip.parse().unwrap(), true));
    }
    let public = "1.1.1.1".parse().unwrap();
    assert!(!permitted(public, false));
    assert!(permitted(public, true));
}

#[test]
fn base_requires_an_explicit_origin_without_credentials_or_query() {
    assert_eq!(
        base_url("https://bucket.example/firmware")
            .unwrap()
            .as_str(),
        "https://bucket.example/firmware/"
    );
    for raw in [
        "",
        "file:///tmp",
        "https:///host",
        "https://user@host",
        "https://host/a/../b",
        "http://host/?query",
        "http://host/#x",
        "http://host/%2e",
        "https://host\\x",
    ] {
        assert!(base_url(raw).is_err(), "{raw}");
    }
}

#[test]
fn manifest_rejects_ambiguous_or_unsafe_entries_before_downloading() {
    for name in [
        "../x",
        "//other/x",
        "https://other/x",
        "a%2fb",
        "a?b",
        "a#b",
        "a\\b",
        ".",
    ] {
        let mut row = entry();
        row["filename"] = json!(name);
        assert!(parse(&json!({"releases":[row]}).to_string()).is_err());
    }
    for (key, value) in [
        ("sha256", "abc"),
        ("channel", "nightly"),
        ("url", "https://other"),
        ("family", ""),
    ] {
        let mut row = entry();
        row[key] = json!(value);
        assert!(parse(&json!({"releases":[row]}).to_string()).is_err());
    }
    let mut row = entry();
    row["vendor"] = json!("ubiquiti");
    row["family"] = json!("wave");
    assert!(parse(&json!({"releases":[row]}).to_string()).is_err());
    assert!(parse(&json!({"releases":[entry(),entry()]}).to_string()).is_err());
}

#[tokio::test]
async fn pinned_mirror_verifies_and_reuses_images_and_refuses_redirects() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mirror = Mirror {
        base: base_url(&format!("http://mirror.invalid:{}/bucket", addr.port())).unwrap(),
        client: transport::pinned_client("mirror.invalid", addr, false)
            .await
            .unwrap(),
    };
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let mut beta = entry();
    beta["version"] = json!("5.12");
    beta["channel"] = json!("beta");
    beta["filename"] = json!("beta.img");
    beta["sha256"] = json!(hex_digest(Sha256::new_with_prefix(b"beta")).to_uppercase());
    let app = Router::new()
        .route(
            "/bucket/manifest.json",
            get(async move || Json(json!({"releases":[entry(),beta]}))),
        )
        .route(
            "/bucket/ePMP-AC-4.6.img",
            get(async move || {
                counter.fetch_add(1, Ordering::SeqCst);
                "abc"
            }),
        )
        .route("/bucket/beta.img", get(async || "beta"))
        .route(
            "/bucket/redirect",
            get(async || Redirect::temporary("/bucket/beta.img")),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert!(mirror.get("redirect", 100).await.is_err());
    assert_eq!(mirror.fetch(&store, None, None).await.unwrap(), 2);
    assert_eq!(mirror.fetch(&store, None, None).await.unwrap(), 0);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let rows: Vec<(String,String)> = sqlx::query_as("SELECT version,channel FROM firmware_releases WHERE vendor='cambium' AND family='epmp' AND sha256 IS NOT NULL ORDER BY version").fetch_all(&store.database).await.unwrap();
    assert_eq!(
        rows,
        [
            ("4.6".into(), "stable".into()),
            ("5.12".into(), "beta".into())
        ]
    );
    server.abort();
}

#[tokio::test]
async fn wrong_digest_leaves_no_release_or_artifact() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let row = parse(&json!({"releases":[entry()]}).to_string())
        .unwrap()
        .remove(0);
    let response = axum::http::Response::new("corrupt").into();
    assert!(matches!(
        row.install(&store, None, &row.url, response, None).await,
        Err(Error::Vendor)
    ));
    let count:i64 = sqlx::query_scalar("SELECT (SELECT count(*) FROM firmware_releases) + (SELECT count(*) FROM firmware_artifacts)").fetch_one(&store.database).await.unwrap();
    assert_eq!(count, 0);
}

#[test]
fn cambium_mirror_prereleases_cannot_become_automatic_stable_targets() {
    let mut row = entry();
    row["family"] = json!("epmp-ac");
    for (version, channel) in [
        ("5.13-RC1", "rc"),
        ("5.13-beta2", "beta"),
        ("5.13-RC2", "stable"),
    ] {
        row["version"] = json!(version);
        row["channel"] = json!(channel);
        let rows = parse(&json!({"releases":[row]}).to_string()).unwrap();
        assert_eq!(rows[0].channel, "beta");
    }
    row["version"] = json!("5.12.0");
    assert!(parse(&json!({"releases":[row]}).to_string()).is_err());
}
