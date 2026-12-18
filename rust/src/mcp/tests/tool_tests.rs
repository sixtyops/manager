use serde_json::{Value, json};

use super::super::client::scrub_text;
use super::{
    PASSWORD, SESSION_SECRET, TOKEN, USERNAME, assert_no_secrets, call_tool, cookie_client,
    login_client, rpc, start_mock, start_mock_inner, tool_text,
};
#[tokio::test]
async fn scrub_text_redacts_repeated_markers_and_terminates() {
    let scrubbed = scrub_text(
        "session_id=AAA111 Bearer BBB222 session_id=CCC333 Bearer DDD444",
        &[],
    );
    assert_eq!(
        scrubbed,
        "session_id=[redacted] Bearer [redacted] session_id=[redacted] Bearer [redacted]"
    );
    let trailing = scrub_text("session_id=", &[]);
    assert_eq!(trailing, "session_id=");
    assert_eq!(
        scrub_text("session_id= session_id=real-secret", &[]),
        "session_id= session_id=[redacted]"
    );
    assert_eq!(
        scrub_text("Bearer  Bearer real-token", &[]),
        "Bearer  Bearer [redacted]"
    );
}

#[tokio::test]
async fn unknown_methods_and_write_execution_tools_are_refused() {
    let (base, _records) = start_mock(false).await;
    let client = cookie_client(&base);
    let unknown_method = rpc(
        &client,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/execute" }),
    )
    .await;
    assert_eq!(unknown_method["error"]["code"], -32601);

    for name in [
        "run_config_job",
        "approve_config_job",
        "arm_grant",
        "execute_write",
        "delete_device",
        "update_radio",
        "no_such_tool",
    ] {
        let refused = call_tool(&client, name, json!({})).await;
        assert_eq!(refused["error"]["code"], -32602, "{name}: {refused}");
    }
}

#[tokio::test]
async fn credential_arguments_are_refused_without_echoing_secrets() {
    let (base, records) = start_mock(false).await;
    let client = cookie_client(&base);
    for arguments in [
        json!({ "ip": "192.0.2.10", "password": PASSWORD }),
        json!({ "api_token": TOKEN }),
        json!({ "cookie": "session_id=abc" }),
        json!({ "username": USERNAME, "password": PASSWORD }),
    ] {
        let refused = call_tool(&client, "get_device_backup_latest", arguments).await;
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
        assert_no_secrets(&refused.to_string());
    }
    assert!(records.lock().unwrap().is_empty());
}

#[tokio::test]
async fn every_tool_hits_the_exact_manager_route() {
    let (base, records) = start_mock(false).await;
    let client = cookie_client(&base);

    let devices = call_tool(&client, "list_devices", json!({ "limit": 5 })).await;
    assert_eq!(devices["result"]["isError"], false, "{devices}");
    assert_eq!(
        devices["result"]["structuredContent"]["aps"][0]["ip"],
        "192.0.2.10"
    );
    assert_eq!(devices["result"]["structuredContent"]["cpes"][0]["id"], 2);

    let sites = call_tool(&client, "list_sites", json!({})).await;
    assert_eq!(
        sites["result"]["structuredContent"]["sites"][0]["name"],
        "North"
    );

    let backup = call_tool(
        &client,
        "get_device_backup_latest",
        json!({ "ip": "192.0.2.10" }),
    )
    .await;
    assert_eq!(backup["result"]["isError"], false, "{backup}");
    assert_eq!(
        backup["result"]["structuredContent"]["config"]["syslog_server"],
        "192.0.2.99"
    );
    assert_no_secrets(&backup.to_string());

    let standards = call_tool(&client, "get_standards", json!({})).await;
    assert_eq!(
        standards["result"]["structuredContent"]["fields"]["ntp"],
        "192.0.2.20"
    );

    let drift_response = call_tool(
        &client,
        "get_standards_drift",
        json!({ "status": "drift", "vendor": "tachyon", "limit": 10 }),
    )
    .await;
    assert_eq!(
        drift_response["result"]["isError"], false,
        "{drift_response}"
    );

    let audit = call_tool(&client, "get_audit_verify", json!({})).await;
    assert_eq!(audit["result"]["structuredContent"]["verified"], true);

    let preview = call_tool(
        &client,
        "preview_standard",
        json!({
            "scope": { "level": "global", "id": "all" },
            "apply_method": "standard_apply",
            "standard": { "ntp_server": "192.0.2.20" }
        }),
    )
    .await;
    assert_eq!(preview["result"]["isError"], false, "{preview}");

    let saved_draft = call_tool(
        &client,
        "create_standard_draft",
        json!({
            "scope": "site:1",
            "fields": { "syslog_server": "192.0.2.99" }
        }),
    )
    .await;
    assert_eq!(saved_draft["result"]["isError"], false, "{saved_draft}");

    let seen = records.lock().unwrap().clone();
    let calls: Vec<String> = seen
        .iter()
        .map(|record| format!("{} {}", record.method, record.uri))
        .collect();
    assert_eq!(
        calls,
        [
            "GET /api/aps?limit=5",
            "GET /api/cpes?limit=5",
            "GET /api/sites",
            "GET /api/configs/192.0.2.10/latest",
            "GET /api/standards?scope=global%3Aall",
            "GET /api/standards/drift?vendor=tachyon&status=drift&limit=10",
            "GET /api/audit/verify",
            "POST /api/config-jobs/preview",
            "POST /api/standards",
        ]
    );
    assert_transport_and_bodies(&seen, &base);
}

fn assert_transport_and_bodies(seen: &[super::Recorded], base: &str) {
    for record in seen {
        assert_eq!(
            record.authorization, None,
            "session auth must not send an Authorization header"
        );
        assert_eq!(
            record.cookie.as_deref(),
            Some(format!("session_id={SESSION_SECRET}").as_str()),
            "session cookie must travel in the Cookie header only"
        );
        assert_eq!(
            record.origin.as_deref(),
            Some(base),
            "unsafe Manager routes need a matching Origin header"
        );
    }
    let preview_body: Value = serde_json::from_str(&seen[7].body).unwrap();
    assert_eq!(
        preview_body,
        json!({
            "scope": { "level": "global", "id": "all" },
            "apply_method": "standard_apply",
            "standard": { "ntp_server": "192.0.2.20" }
        })
    );
    let draft_body: Value = serde_json::from_str(&seen[8].body).unwrap();
    assert_eq!(
        draft_body,
        json!({
            "scope": { "level": "site", "id": "1" },
            "fields": { "syslog_server": "192.0.2.99" }
        })
    );
}

#[tokio::test]
async fn login_credentials_sign_in_once_and_never_leak() {
    let (base, records) = start_mock(false).await;
    let client = login_client(&base);
    let sites = call_tool(&client, "list_sites", json!({})).await;
    assert_eq!(sites["result"]["isError"], false, "{sites}");
    assert_no_secrets(&sites.to_string());
    assert_no_secrets(&tool_text(&sites));

    let seen = records.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].uri, "/login");
    assert!(
        seen[0].body.contains("username=operator.user"),
        "{}",
        seen[0].body
    );
    assert_eq!(seen[0].origin.as_deref(), Some(base.as_str()));
    assert_eq!(seen[1].method, "GET");
    assert_eq!(seen[1].uri, "/api/sites");
    assert_eq!(
        seen[1].cookie.as_deref(),
        Some(format!("session_id={SESSION_SECRET}").as_str())
    );

    // The second call reuses the session; no second login.
    let again = call_tool(&client, "list_sites", json!({})).await;
    assert_eq!(again["result"]["isError"], false, "{again}");
    assert_eq!(records.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn manager_errors_are_tool_errors_without_secrets() {
    let (base, _records) = start_mock(true).await;
    let client = login_client(&base);
    let failed = call_tool(&client, "list_sites", json!({})).await;
    assert_eq!(failed["result"]["isError"], true);
    let text = tool_text(&failed);
    assert!(text.contains("HTTP 500"), "{text}");
    assert_no_secrets(&failed.to_string());
    assert_no_secrets(&text);
}

#[tokio::test]
async fn invalid_backup_ip_is_a_tool_error_without_any_http_call() {
    let (base, records) = start_mock(false).await;
    let client = cookie_client(&base);
    for arguments in [json!({ "ip": "not-an-ip" }), json!({})] {
        let failed = call_tool(&client, "get_device_backup_latest", arguments).await;
        assert_eq!(failed["result"]["isError"], true, "{failed}");
    }
    assert!(records.lock().unwrap().is_empty());
}

#[tokio::test]
async fn scrubbed_output_redacts_sensitive_keys_and_secret_substrings() {
    let (base, _records) = start_mock(false).await;
    let client = login_client(&base);
    let backup = call_tool(
        &client,
        "get_device_backup_latest",
        json!({ "ip": "192.0.2.10" }),
    )
    .await;
    let text = tool_text(&backup);
    assert_no_secrets(&backup.to_string());
    assert_no_secrets(&text);
    assert!(text.contains("[redacted]"), "{text}");
    let structured = &backup["result"]["structuredContent"];
    assert_eq!(structured["config"]["password"], "[redacted]");
    assert_eq!(structured["config"]["syslog_server"], "192.0.2.99");
}

#[tokio::test]
async fn nested_credential_fields_are_refused_but_secret_references_pass() {
    let (base, records) = start_mock(false).await;
    let client = cookie_client(&base);
    for fields in [
        json!({ "password": "x" }),
        json!({ "items": [{ "token": "x" }] }),
        json!({ "snmp_community": "public" }),
        json!({ "secret": "raw-value" }),
        json!({ "secret": { "id": "ref-1", "version": 1, "value": "raw" } }),
    ] {
        let refused = call_tool(
            &client,
            "create_standard_draft",
            json!({ "scope": "site:1", "fields": fields }),
        )
        .await;
        assert_eq!(refused["error"]["code"], -32602, "{fields}: {refused}");
    }
    assert!(records.lock().unwrap().is_empty());
    let accepted = call_tool(&client, "create_standard_draft", json!({ "scope": "site:1", "fields": { "snmp": { "secret": { "id": "ref-1", "version": 1 } } } })).await;
    assert_eq!(accepted["result"]["isError"], false, "{accepted}");
    assert_eq!(records.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn expired_session_triggers_single_relogin_and_retry() {
    let (base, records) = start_mock_inner(false, true).await;
    let client = login_client(&base);
    let sites = call_tool(&client, "list_sites", json!({})).await;
    assert_eq!(sites["result"]["isError"], false, "{sites}");
    let seen = records.lock().unwrap().clone();
    let calls: Vec<String> = seen
        .iter()
        .map(|r| format!("{} {}", r.method, r.uri))
        .collect();
    assert_eq!(
        calls,
        [
            "POST /login",
            "GET /api/sites",
            "POST /login",
            "GET /api/sites"
        ]
    );
}

#[tokio::test]
async fn ipv6_backup_ip_is_percent_encoded() {
    let (base, records) = start_mock(false).await;
    let client = cookie_client(&base);
    let backup = call_tool(
        &client,
        "get_device_backup_latest",
        json!({ "ip": "2001:db8::1" }),
    )
    .await;
    assert_eq!(backup["result"]["isError"], false, "{backup}");
    let seen = records.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].uri, "/api/configs/2001%3Adb8%3A%3A1/latest");
}

#[tokio::test]
async fn login_accepts_host_prefixed_session_cookie() {
    use axum::{Router, http::HeaderValue, response::IntoResponse, routing::any};
    let app = Router::new().fallback(any(|req: axum::extract::Request| async move {
        if req.uri().path() == "/login" {
            let cookie = HeaderValue::from_str(&format!(
                "__Host-session_id={SESSION_SECRET}; Path=/; HttpOnly; Secure"
            ))
            .unwrap();
            return (
                axum::http::StatusCode::SEE_OTHER,
                [(axum::http::header::SET_COOKIE, cookie)],
            )
                .into_response();
        }
        let sent = req
            .headers()
            .get(axum::http::header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        axum::Json(json!({ "sites": [], "cookie": sent })).into_response()
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = login_client(&base);
    let sites = call_tool(&client, "list_sites", json!({})).await;
    assert_eq!(sites["result"]["isError"], false, "{sites}");
}
