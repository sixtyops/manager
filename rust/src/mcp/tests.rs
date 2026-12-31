use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use super::client::{Auth, ManagerClient};
use super::handle_request;

mod readouts;
mod tool_tests;

const TOKEN: &str = "sk-TESTTOKENSECRET";
const PASSWORD: &str = "pw-TESTPASSWORDSECRET";
const SESSION_SECRET: &str = "TESTSESSIONSECRETVALUE00000000001";
const USERNAME: &str = "operator.user";

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    uri: String,
    body: String,
    cookie: Option<String>,
    authorization: Option<String>,
    origin: Option<String>,
}

#[derive(Clone)]
struct MockState {
    records: Arc<Mutex<Vec<Recorded>>>,
    fail: bool,
    unauthorized_once: Arc<Mutex<bool>>,
}

async fn mock_handler(State(state): State<MockState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, 64 * 1024)
        .await
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let recorded = Recorded {
        method: parts.method.as_str().to_owned(),
        uri: parts.uri.path_and_query().map_or_else(
            || parts.uri.path().to_owned(),
            |value| value.as_str().to_owned(),
        ),
        body: text,
        cookie: parts
            .headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned),
        authorization: parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned),
        origin: parts
            .headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned),
    };
    state.records.lock().unwrap().push(recorded);
    let armed = parts.uri.path() != "/login" && {
        let mut flag = state.unauthorized_once.lock().unwrap();
        let armed = *flag;
        *flag = false;
        armed
    };
    if armed {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({ "detail": "session expired" })),
        )
            .into_response();
    }
    let secret_cookie =
        HeaderValue::from_str(&format!("session_id={SESSION_SECRET}; Path=/; HttpOnly")).unwrap();
    if state.fail {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(header::SET_COOKIE, secret_cookie)],
            axum::Json(json!({
                "detail": format!("boom {TOKEN} session_id={SESSION_SECRET}")
            })),
        )
            .into_response();
    }
    if let Some(body) = readouts::fixture(parts.uri.path()) {
        return json_response(body);
    }
    match parts.uri.path() {
        "/login" => (
            StatusCode::SEE_OTHER,
            [
                (header::LOCATION, HeaderValue::from_static("/")),
                (header::SET_COOKIE, secret_cookie),
            ],
            Body::empty(),
        )
            .into_response(),
        "/api/aps" => json_response(json!({ "aps": [{ "id": 1, "ip": "192.0.2.10" }] })),
        "/api/cpes" => json_response(json!({ "cpes": [{ "id": 2, "ip": "192.0.2.11" }] })),
        "/api/sites" => json_response(json!({ "sites": [{ "id": 1, "name": "North" }] })),
        "/api/audit/verify" => json_response(json!({ "verified": true, "checked": 3 })),
        "/api/standards/drift" => {
            json_response(json!({ "items": [], "total": 0, "next_offset": null }))
        }
        "/api/standards" if parts.method == axum::http::Method::POST => {
            json_response(json!({ "fields": { "syslog_server": "192.0.2.99" } }))
        }
        "/api/standards" => json_response(json!({ "fields": { "ntp": "192.0.2.20" } })),
        "/api/config-jobs/preview" => {
            json_response(json!({ "state": "eligible", "targets": [{ "id": 1 }] }))
        }
        path if path.starts_with("/api/configs/") => json_response(json!({
            "ip": "192.0.2.10",
            "config": {
                "syslog_server": "192.0.2.99",
                "password": PASSWORD,
                "note": format!("leaked session_id={SESSION_SECRET}")
            }
        })),
        _ => json_response(json!({ "ok": true })),
    }
}

fn json_response(value: Value) -> Response {
    let cookie =
        HeaderValue::from_str(&format!("session_id={SESSION_SECRET}; Path=/; HttpOnly")).unwrap();
    ([(header::SET_COOKIE, cookie)], axum::Json(value)).into_response()
}

async fn start_mock(fail: bool) -> (String, Arc<Mutex<Vec<Recorded>>>) {
    start_mock_inner(fail, false).await
}

async fn start_mock_inner(
    fail: bool,
    unauthorized_once: bool,
) -> (String, Arc<Mutex<Vec<Recorded>>>) {
    let records = Arc::new(Mutex::new(Vec::new()));
    let state = MockState {
        records: Arc::clone(&records),
        fail,
        unauthorized_once: Arc::new(Mutex::new(unauthorized_once)),
    };
    let app = Router::new().fallback(mock_handler).with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://127.0.0.1:{port}"), records)
}

fn cookie_client(base: &str) -> ManagerClient {
    ManagerClient::new(
        base,
        Auth::Cookie(format!("session_id={SESSION_SECRET}").into()),
    )
}

fn login_client(base: &str) -> ManagerClient {
    ManagerClient::new(
        base,
        Auth::Login {
            username: USERNAME.to_owned(),
            password: PASSWORD.to_owned().into(),
            session: Mutex::new(None),
        },
    )
}

async fn rpc(client: &ManagerClient, request: Value) -> Value {
    handle_request(client, &request)
        .await
        .expect("request with an id must produce a response")
}

async fn call_tool(client: &ManagerClient, name: &str, arguments: Value) -> Value {
    rpc(
        client,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }),
    )
    .await
}

fn tool_text(response: &Value) -> String {
    response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn assert_no_secrets(serialized: &str) {
    for secret in [TOKEN, PASSWORD, SESSION_SECRET] {
        assert!(
            !serialized.contains(secret),
            "response leaked a secret value: {serialized}"
        );
    }
}

#[tokio::test]
async fn initialize_ping_and_notifications_follow_json_rpc() {
    let (base, _records) = start_mock(false).await;
    let client = cookie_client(&base);
    let initialized = rpc(
        &client,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2099-99-99-unknown", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"} }
        }),
    )
    .await;
    assert_eq!(initialized["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(
        initialized["result"]["serverInfo"]["name"],
        "sixtyops-manager"
    );
    let instructions = initialized["result"]["instructions"].as_str().unwrap();
    assert!(
        instructions.contains("Hardware YubiKey Arming"),
        "{instructions}"
    );
    assert!(instructions.contains("Global Stop"), "{instructions}");

    let ping = rpc(
        &client,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
    )
    .await;
    assert_eq!(ping["id"], 2);
    assert!(ping["result"].is_object());

    let notification = handle_request(
        &client,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;
    assert!(notification.is_none());
}

#[tokio::test]
async fn tools_list_has_only_read_and_planning_tools_with_schemas() {
    let (base, _records) = start_mock(false).await;
    let client = cookie_client(&base);
    let listed = rpc(
        &client,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    let tools = listed["result"]["tools"].as_array().unwrap().clone();
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "list_devices",
            "list_sites",
            "get_device_backup_latest",
            "get_standards",
            "get_standards_drift",
            "get_audit_verify",
            "preview_standard",
            "create_standard_draft",
            "get_topology",
            "get_firmware_targets",
            "get_firmware_live",
            "list_firmware_rollouts",
            "get_firmware_rollout",
            "get_next_window",
            "get_system_status",
            "list_device_backups",
            "list_audit_events",
        ]
    );
    for tool in &tools {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        let description = tool["description"].as_str().unwrap();
        assert!(
            description.contains("Hardware YubiKey Arming"),
            "{description}"
        );
        assert!(description.contains("Global Stop"), "{description}");
        for forbidden in [
            "execute",
            "run_config",
            "approve",
            "arm_grant",
            "delete_",
            "write_config",
        ] {
            assert!(
                !tool["name"].as_str().unwrap().contains(forbidden),
                "write-execution tool slipped in: {tool}"
            );
        }
    }
    let backup = tools
        .iter()
        .find(|tool| tool["name"] == "get_device_backup_latest")
        .unwrap();
    assert_eq!(backup["inputSchema"]["required"], json!(["ip"]));
    let draft_desc = tools
        .iter()
        .find(|tool| tool["name"] == "create_standard_draft")
        .unwrap()["description"]
        .as_str()
        .unwrap();
    assert!(
        draft_desc.contains("POST /api/standards")
            && draft_desc.contains("drift tracking")
            && draft_desc.contains("saved standard in Manager"),
        "{draft_desc}"
    );
    assert!(
        draft_desc.contains("never pushes changes to any radio")
            && draft_desc
                .contains("separate preview, approval, and physical Hardware YubiKey Arming"),
        "{draft_desc}"
    );
}

#[tokio::test]
async fn prompts_list_and_get_cover_both_builtin_prompts() {
    let (base, _records) = start_mock(false).await;
    let client = cookie_client(&base);
    let listed = rpc(
        &client,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "prompts/list" }),
    )
    .await;
    let names: Vec<&str> = listed["result"]["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|prompt| prompt["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["suggest_standards_from_fleet", "onboard_wisp_fleet"]
    );

    for (name, required) in [
        (
            "suggest_standards_from_fleet",
            [
                "list_sites",
                "list_devices",
                "get_device_backup_latest",
                "get_standards",
                "get_standards_drift",
                "syslog",
                "NTP",
                "client isolation",
                "rogue DHCP",
                "max bridge table",
                "Cambium CPE DHCP",
                "SNMP",
                "MANAGER_AUDIT_SYSLOG_ADDR",
                "RFC 5424",
                "create_standard_draft",
                "preview_standard",
                "Hardware YubiKey",
                "Global Stop",
            ]
            .as_slice(),
        ),
        (
            "onboard_wisp_fleet",
            [
                "Frictionless Human Setup",
                "named human account",
                "hardware YubiKey",
                "IP, username, and password",
                "TLS certificate pin",
                "vendor, model, role, and SNMP Site",
                "suggest_standards_from_fleet",
            ]
            .as_slice(),
        ),
    ] {
        let got = rpc(
            &client,
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "prompts/get",
                "params": { "name": name, "arguments": {} }
            }),
        )
        .await;
        let text = got["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(got["result"]["messages"][0]["role"], "user");
        for needle in required {
            assert!(text.contains(needle), "{name} prompt missing {needle:?}");
        }
    }

    let unknown = rpc(
        &client,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "prompts/get",
            "params": { "name": "no_such_prompt" }
        }),
    )
    .await;
    assert_eq!(unknown["error"]["code"], -32602);
}
