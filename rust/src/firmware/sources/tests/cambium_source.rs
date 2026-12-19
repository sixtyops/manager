use super::*;
use cambium::Cambium;
use std::collections::HashSet;

const PAGE: &str = include_str!("cambium.json");

fn parse(body: &str) -> Result<Vec<Release>, Error> {
    Cambium.parse(&Cambium.families()[0], body)
}

#[test]
fn one_manifest_lists_all_variants_and_caches_each_latest_once() {
    let rows = parse(PAGE).unwrap();
    assert_eq!(rows.len(), 237);
    assert_eq!(
        rows.iter()
            .map(|r| &r.version)
            .collect::<HashSet<_>>()
            .len(),
        41
    );
    let mut unique = HashSet::new();
    for row in &rows {
        assert!(unique.insert((&row.family, &row.version)));
        assert_eq!(row.vendor, "cambium");
        assert_eq!(row.channel, "stable");
        assert_eq!(row.auto_download, row.version == "5.12.0");
    }
    let latest: Vec<_> = rows.iter().filter(|r| r.auto_download).collect();
    assert_eq!(latest.len(), 10);
    for (family, stem) in [
        ("epmp-ac", "ePMP-AC"),
        ("epmp-ax", "ePMP-AX"),
        ("epmp-ac-f300-13l", "ePMP-AC-F300-13L_F300-25L"),
        ("epmp-n-gps", "ePMP-GPS_Synced"),
        ("epmp-n-non-gps", "ePMP-NonGPS_Synced"),
        ("epmp-n-yunlink", "ePMP-Force130"),
        ("epmp-n-ubntxm", "UBNTXM"),
        ("epmp-n-ubntxw", "UBNTXW"),
        ("epmp-n-intelbras", "INTELBRAS"),
        ("epmp-n-mikrotik", "MIKROTIK-sxtlite5"),
    ] {
        let row = latest.iter().find(|r| r.family == family).unwrap();
        assert!(row.url.starts_with(&format!(
            "https://device-image.cloud.cambiumnetworks.com/ePMP/5.12.0/{stem}-v5.12.0."
        )));
    }
}

#[test]
fn invalid_or_conflicting_images_fail_closed() {
    for body in ["{}", "bad", r#"{"latest_fw":{},"all_fw":{}}"#] {
        assert!(parse(body).is_err());
    }
    let mut page: Value = serde_json::from_str(PAGE).unwrap();
    page["all_fw"].as_object_mut().unwrap().remove("5.12.0");
    assert_eq!(parse(&page.to_string()).unwrap().len(), 237);
    for path in [
        "https://other.invalid/a.img",
        "//other.invalid/a.img",
        "ePMP/../a.img",
        "ePMP/5.12.0/ePMP-AX-v5.12.0.img",
        "ePMP/5.12.0/ePMP-AC-v5.12.0-RC1.img",
        "ePMP/5.12.0/ePMP-AC-v5.12.0.img?x",
        "ePMP/5.11.0/ePMP-AC-v5.12.0.img",
        "ePMP/5.12.0/ePMP-AC-v5.12.0.tar.gz",
        "ePMP/5.12.0/%2fePMP-AC-v5.12.0.img",
    ] {
        page["latest_fw"]["AC"]["MAIN"]["imagePath"] = json!(path);
        assert!(parse(&page.to_string()).is_err(), "{path}");
    }
    assert!(parse(&PAGE.replacen("ePMP/5.12.0/ePMP-AC-v", "ePMP/5.12/ePMP-AC-v", 1)).is_err());
    assert!(parse(&PAGE.replace("5.12.0", "5.12.0-beta1")).is_err());
    assert!(parse(&PAGE.replace("5.12.0", "5.2.0")).is_err());
}

#[tokio::test]
async fn transport_rejects_foreign_origins_redirects_and_oversize_responses() {
    use axum::{Router, response::Redirect, routing::get};
    for host in [
        "http://device-image.cloud.cambiumnetworks.com",
        "https://device-image.cloud.cambiumnetworks.com.evil",
        "https://device-image.cloud.cambiumnetworks.com@127.0.0.1",
        "https://device-image.cloud.cambiumnetworks.com:444",
    ] {
        assert!(binary_name(&Cambium, &format!("{host}/ePMP/5.12.0/ePMP-AC-v5.12.0.img")).is_err());
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client = transport::pinned_client("vendor.invalid", addr, false)
        .await
        .unwrap();
    let app = Router::new()
        .route(
            "/manifest",
            get(async move || Redirect::temporary(&format!("http://{addr}/image"))),
        )
        .route("/image", get(async || "abcd"));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for (path, limit) in [("image", 3), ("manifest", 100)] {
        let url = format!("http://vendor.invalid:{}/{path}", addr.port())
            .parse()
            .unwrap();
        assert!(transport::request(&client, url, limit).await.is_err());
    }
    server.abort();
}

#[tokio::test]
async fn catalog_records_local_digest_and_reuses_each_latest_image() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    for row in parse(PAGE).unwrap() {
        if row.auto_download {
            let name = binary_name(&Cambium, &row.url).unwrap();
            let family = Cambium
                .families()
                .iter()
                .find(|f| f.family == row.family)
                .unwrap();
            assert!(
                row.install(&store, None, name, response(""), None)
                    .await
                    .is_err()
            );
            row.install(&store, None, name, response(family.family), None)
                .await
                .unwrap();
            let digest = hex_digest(Sha256::new_with_prefix(family.family));
            let stored: (String, String) = sqlx::query_as(
                "SELECT checksum,sha256 FROM firmware_releases WHERE family=? AND version='5.12.0'",
            )
            .bind(family.family)
            .fetch_one(&store.database)
            .await
            .unwrap();
            assert_eq!(stored, (digest.clone(), digest));
            assert!(
                row.install(&store, None, name, response("changed"), None)
                    .await
                    .is_err()
            );
        }
        assert!(
            !row.download(&store, &Cambium, None, None, false)
                .await
                .unwrap()
        );
    }
    let app = router(store).layer(Extension(Admin::for_test()));
    let (status, catalog) = call(app, "GET", "/api/firmware/releases", None).await;
    assert_eq!(status, StatusCode::OK);
    let families: Vec<_> = catalog["families"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["vendor"] == "cambium")
        .collect();
    assert_eq!(families.len(), 10);
    for family in families {
        assert_eq!(family["target"]["version"], "5.12.0");
        assert_eq!(family["releases"][1]["downloaded"], false);
    }
}

#[tokio::test]
async fn approved_uploads_remain_selectable_alongside_public_history() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let historical = parse(PAGE)
        .unwrap()
        .into_iter()
        .find(|r| r.family == "epmp-ac" && r.version == "5.11.1")
        .unwrap();
    historical.discover(&store).await.unwrap();
    for (id, version) in [(1, "5.11.1"), (2, "5.13-RC1"), (3, "5.13-beta1")] {
        let digest = format!("{id:064x}");
        sqlx::query("INSERT INTO firmware_artifacts(sha256,filename,size) VALUES(?,?,1)")
            .bind(&digest)
            .bind(format!("epmp-ac-{version}.img"))
            .execute(&store.database)
            .await
            .unwrap();
        sqlx::query("INSERT INTO firmware_approvals(sha256,vendor,model,running_version,target_version) VALUES(?,'cambium','ePMP AC','5.10.0',?)")
            .bind(digest).bind(version).execute(&store.database).await.unwrap();
    }
    let app = router(store).layer(Extension(Admin::for_test()));
    let (_, catalog) = call(app, "GET", "/api/firmware/releases", None).await;
    let family = catalog["families"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["family"] == "epmp-ac")
        .unwrap();
    assert!(family["target"].is_null());
    let rows = family["releases"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter()
            .all(|r| r["channel"] == "uploaded" && r["downloaded"] == true)
    );
}
