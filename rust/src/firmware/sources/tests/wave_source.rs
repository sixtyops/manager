use super::*;
use crate::firmware::sources::wave::Wave;

const PAGE: &str = include_str!("wave.json");

fn parse(page: &str) -> Result<Vec<Release>, Error> {
    Wave.parse(&Wave.families()[0], page)
}

#[test]
fn wave_separates_products_and_selects_latest_per_major_and_channel() {
    let rows = parse(PAGE).unwrap();
    assert_eq!(rows.len(), 8);
    assert_eq!(
        rows.iter()
            .filter(|r| r.auto_download)
            .map(|r| (r.version.as_str(), r.channel))
            .collect::<Vec<_>>(),
        [
            ("4.1.3-RC2", "beta"),
            ("4.1.2", "stable"),
            ("3.2.2", "stable"),
            ("3.2.0-beta7", "beta")
        ]
    );
    assert!(
        rows.iter()
            .all(|r| r.checksum.len() == 64 && r.url.contains("/MGMP/"))
    );
    let nano = Wave.parse(&Wave.families()[1], PAGE).unwrap();
    assert_eq!(nano.len(), 1);
    assert!(nano[0].url.contains("/GMC/"));
    assert_eq!(nano[0].family, Wave.families()[1].family);
    assert_eq!(rows[0].family, Wave.families()[0].family);
    assert_eq!(Wave.families()[1].models(), &["Wave-Nano"]);
    assert!(Wave.families()[0].models().contains(&"Wave-AP"));
    assert!(Wave.families()[0].models().contains(&"Wave-AP-Micro"));
    assert!(!Wave.families()[0].models().contains(&"Wave-Nano"));
}

#[test]
fn wave_versions_sort_numerically_with_stable_after_prereleases() {
    let family = &Wave.families()[0];
    let ordered = [
        "3.10.0",
        "4.1.0-BETA",
        "4.1.0-beta2",
        "4.1.0-RC",
        "4.1.0-RC2",
        "4.1.0-RC10",
        "v4.1.0",
        "4.1.1",
    ];
    assert!(
        ordered
            .windows(2)
            .all(|pair| family.version_key(pair[0]) < family.version_key(pair[1]))
    );
    for value in [
        "4",
        "3.2",
        "4.1.2.1",
        "4.01.2",
        "4.1.2-RC-1",
        "4.1.2-BETA2x",
        "4.1.2-",
        "4.1.2-dev",
        "4.1.2-RC4294967296",
        "vv4.1.2",
    ] {
        assert!(family.version_key(value).is_none(), "{value}");
    }
}

fn fixture(row: &Value) -> String {
    json!({"_embedded":{"firmware":[row]}}).to_string()
}

#[test]
fn wave_rejects_ambiguous_or_untrusted_metadata() {
    let page: Value = serde_json::from_str(PAGE).unwrap();
    let row = &page["_embedded"]["firmware"][0];
    for bad in [
        "{}",
        "invalid",
        r#"{"_embedded":{"firmware":[]}}"#,
        &json!({"_embedded":{"firmware":[row,row]}}).to_string(),
    ] {
        assert!(parse(bad).is_err());
    }
    for (field, value) in [
        ("platform", "airfiber"),
        ("product", "GMC"),
        ("channel", "private"),
        ("version", "v4.1.0"),
        ("sha256_checksum", "invalid"),
    ] {
        let mut bad = row.clone();
        bad[field] = json!(value);
        assert!(parse(&fixture(&bad)).is_err(), "{field}");
    }
    assert!(parse(&PAGE.replace("-wave-4.1.2-", "-wave-4.1.2-RC2-")).is_err());
    let mut rc = page["_embedded"]["firmware"][2].clone();
    rc["channel"] = json!("release");
    assert!(parse(&fixture(&rc)).is_err());
    let mut legacy = row.clone();
    legacy.as_object_mut().unwrap().remove("sha256_checksum");
    assert_eq!(parse(&fixture(&legacy)).unwrap()[0].checksum, row["md5"]);
    legacy["md5"] = json!("g".repeat(32));
    assert!(parse(&fixture(&legacy)).is_err());
}

#[test]
fn wave_accepts_only_direct_vendor_images() {
    assert!(
        Wave.pages()
            .starts_with("https://fw-update.ui.com/api/firmware?")
    );
    for prefix in [
        "http://fw-download.ubnt.com/data/MGMP/",
        "https://fw-download.ubnt.com.evil/data/MGMP/",
        "https://fw-download.ubnt.com@127.0.0.1/data/MGMP/",
        "https://fw-download.ubnt.com:444/data/MGMP/",
        "https://fw-update.ui.com/data/MGMP/",
        "https://169.254.169.254/data/MGMP/",
        "https://fw-download.ubnt.com/data/GMC/",
        "https://fw-download.ubnt.com/data/MGMP/../",
        "https://fw-download.ubnt.com/data/MGMP/%2f",
        "https://fw-download.ubnt.com/data/MGMP/?file=",
    ] {
        assert!(
            parse(&PAGE.replace("https://fw-download.ubnt.com/data/MGMP/", prefix)).is_err(),
            "{prefix}"
        );
    }
}

#[tokio::test]
async fn wave_catalog_defaults_to_latest_stable_and_checks_image_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    for mut row in parse(PAGE).unwrap() {
        if !row.auto_download {
            assert!(
                !row.download(&store, &Wave, None, None, false)
                    .await
                    .unwrap()
            );
            continue;
        }
        let bytes = match row.version.as_str() {
            "4.1.3-RC2" => "rc",
            "4.1.2" => "stable",
            "3.2.2" => "older",
            _ => "beta",
        };
        row.checksum = hex_digest(Sha256::new_with_prefix(bytes));
        let name = binary_name(&Wave, &row.url).unwrap();
        assert!(
            row.install(&store, None, name, response("wrong"), None)
                .await
                .is_err()
        );
        row.install(&store, None, name, response(bytes), None)
            .await
            .unwrap();
        assert!(
            !row.download(&store, &Wave, None, None, false)
                .await
                .unwrap()
        );
    }
    let app = router(store).layer(Extension(Admin::for_test()));
    let (_, catalog) = call(app, "GET", "/api/firmware/releases", None).await;
    let family = catalog["families"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["family"] == "wave")
        .unwrap();
    assert_eq!(family["target"]["version"], "4.1.2");
    let releases = family["releases"].as_array().unwrap();
    assert_eq!(releases.len(), 8);
    assert_eq!(releases[0]["version"], "4.1.3-RC2");
    assert_eq!(releases[0]["requires_downgrade"], false);
    assert_eq!(releases.last().unwrap()["requires_downgrade"], true);
}
