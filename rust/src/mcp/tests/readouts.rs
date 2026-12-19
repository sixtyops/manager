use serde_json::{Value, json};

use super::{
    PASSWORD, SESSION_SECRET, TOKEN, assert_no_secrets, call_tool, cookie_client, rpc, start_mock,
    tool_text,
};

pub(super) fn fixture(path: &str) -> Option<Value> {
    Some(match path {
        "/api/topology" => json!({"sites":[{
            "name":"North","routers":[{"hostname":"edge"}],"switches":[{"hostname":"core","parent_device_id":1}],
            "aps":[{"firmware_version":"2.1","cpes":[{"last_error":"timeout","snmp_community":TOKEN}]}]
        }]}),
        "/api/firmware/releases" => json!({"families":[
            {"target":{"pinned":true,"version":"1"},"latest_stable":{"version":"2"},
             "releases":[{"channel":"stable","version":"2"},{"channel":"beta","version":"1.9"},{"channel":"beta","version":"1.8"}]},
            {"releases":[]}
        ],"last_checked_at":101}),
        "/api/firmware/overview" => json!({"windows":[[10,20]],"hourly":[]}),
        "/api/firmware/live" => json!({"stopped":true,"work":{"id":9}}),
        "/api/firmware/rollouts" => json!({"rollouts":[{"id":7,"status":"held"}]}),
        "/api/firmware/rollouts/7" => {
            json!({"id":7,"members":[{"evidence":{"api-key":TOKEN}}],"arming":{"active":false}})
        }
        "/api/firmware/next-window" => json!({"enabled":true,"cutoff_utc_ms":200}),
        "/healthz" => json!({"status":"ok","db":"ok"}),
        "/api/weather/status" => json!({"status":"cold","enabled":true}),
        "/api/settings" => {
            json!({"settings":{"schedule_enabled":"true","slack_webhook_url":TOKEN,"password":PASSWORD}})
        }
        "/api/config/stop" => {
            json!({"stopped":true,"reason":format!("hold {SESSION_SECRET} Bearer {TOKEN}")})
        }
        "/api/configs/2001%3Adb8%3A%3A1" => json!({"history":[{"id":5,"captured_at":100}]}),
        "/api/audit" => json!({"items":[{"action":"stop.set","timestamp":12}],"total":3}),
        _ => return None,
    })
}

#[tokio::test]
async fn readouts_use_only_expected_gets_and_scrub_both_result_formats() {
    let (base, records) = start_mock(false).await;
    let client = cookie_client(&base);
    for (name, args, pointer, expected) in [
        (
            "get_topology",
            json!({}),
            "/sites/0/aps/0/cpes/0/last_error",
            json!("timeout"),
        ),
        (
            "get_firmware_targets",
            json!({}),
            "/families/0/latest_beta/version",
            json!("1.9"),
        ),
        ("get_firmware_live", json!({}), "/work/id", json!(9)),
        (
            "list_firmware_rollouts",
            json!({}),
            "/rollouts/0/status",
            json!("held"),
        ),
        (
            "get_firmware_rollout",
            json!({"id":7}),
            "/arming/active",
            json!(false),
        ),
        ("get_next_window", json!({}), "/cutoff_utc_ms", json!(200)),
        (
            "get_system_status",
            json!({}),
            "/global_stop/stopped",
            json!(true),
        ),
        (
            "list_device_backups",
            json!({"ip":"2001:db8::1","limit":10,"offset":1}),
            "/history/0/captured_at",
            json!(100),
        ),
        (
            "list_audit_events",
            json!({"limit":2,"offset":1}),
            "/items/0/action",
            json!("stop.set"),
        ),
    ] {
        let reply = call_tool(&client, name, args).await;
        assert_no_secrets(&reply.to_string());
        assert_eq!(reply["result"]["isError"], false, "{name}");
        let data = &reply["result"]["structuredContent"];
        assert_eq!(data.pointer(pointer), Some(&expected), "{name}");
        assert_eq!(
            &serde_json::from_str::<Value>(&tool_text(&reply)).unwrap(),
            data
        );
        check_fields(name, data);
    }
    let requests = records.lock().unwrap();
    assert!(
        requests
            .iter()
            .all(|r| r.method == "GET" && r.body.is_empty())
    );
    assert_eq!(
        requests.iter().map(|r| r.uri.as_str()).collect::<Vec<_>>(),
        [
            "/api/topology",
            "/api/firmware/releases",
            "/api/firmware/overview",
            "/api/firmware/live",
            "/api/firmware/rollouts",
            "/api/firmware/rollouts/7?include_evidence=true",
            "/api/firmware/next-window",
            "/healthz",
            "/api/weather/status",
            "/api/settings",
            "/api/config/stop",
            "/api/configs/2001%3Adb8%3A%3A1?limit=10&offset=1",
            "/api/audit?limit=2&offset=1"
        ]
    );
}

#[tokio::test]
async fn schemas_match_required_arguments_and_reject_credentials_before_http() {
    let (base, records) = start_mock(false).await;
    let client = cookie_client(&base);
    let result = rpc(
        &client,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .await;
    for tool in result["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| {
            crate::mcp::readouts::READOUTS
                .iter()
                .any(|(name, _, _)| tool["name"] == *name)
        })
    {
        let name = tool["name"].as_str().unwrap();
        let schema = &tool["inputSchema"];
        assert_eq!(schema["additionalProperties"], false);
        match name {
            "list_device_backups" => assert_eq!(schema["required"], json!(["ip"])),
            "get_firmware_rollout" => assert_eq!(schema["required"], json!(["id"])),
            "list_audit_events" => assert_eq!(schema["properties"]["limit"]["maximum"], 100),
            _ => assert_eq!(schema["properties"], json!({})),
        }
        for args in [
            json!({"nested":[{"apiKey":TOKEN}]}),
            json!({"private_key":PASSWORD}),
            json!([{"password":PASSWORD}]),
        ] {
            let reply = call_tool(&client, name, args).await;
            assert_eq!(reply["error"]["code"], -32602, "{name}");
            assert_no_secrets(&reply.to_string());
        }
    }
    assert!(records.lock().unwrap().is_empty());
}

#[tokio::test]
async fn invalid_paths_and_pages_do_not_reach_manager() {
    let (base, records) = start_mock(false).await;
    let client = cookie_client(&base);
    for (name, args) in [
        ("get_firmware_rollout", json!({})),
        ("get_firmware_rollout", json!({"id":0})),
        ("get_firmware_rollout", json!({"id":"7/step"})),
        ("list_device_backups", json!({"ip":"../export"})),
        ("list_device_backups", json!({"ip":"192.0.2.1","limit":501})),
        ("list_audit_events", json!({"limit":101})),
        ("list_audit_events", json!({"offset":-1})),
    ] {
        assert_eq!(
            call_tool(&client, name, args).await["result"]["isError"],
            true
        );
    }
    assert!(records.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_status_does_not_report_clear_gates_or_echo_error_details() {
    let (base, _) = start_mock(true).await;
    let reply = call_tool(&cookie_client(&base), "get_system_status", json!({})).await;
    assert_no_secrets(&reply.to_string());
    assert_eq!(reply["result"]["isError"], true);
    assert!(reply["result"].get("structuredContent").is_none());
    assert!(tool_text(&reply).contains("HTTP 500"));
}

fn check_fields(name: &str, data: &Value) {
    match name {
        "get_topology" => {
            let site = &data["sites"][0];
            assert_eq!(site["name"], "North");
            assert_eq!(site["routers"][0]["hostname"], "edge");
            assert_eq!(site["switches"][0]["parent_device_id"], 1);
            assert_eq!(site["aps"][0]["firmware_version"], "2.1");
        }
        "get_firmware_targets" => {
            assert_eq!(data["families"][0]["target"]["pinned"], true);
            assert_eq!(data["families"][0]["latest_stable"]["version"], "2");
            assert_eq!(data["families"][1]["latest_beta"], Value::Null);
            assert_eq!(data["overview"]["windows"], json!([[10, 20]]));
        }
        "get_system_status" => {
            assert_eq!(data["health"]["db"], "ok");
            assert_eq!(data["weather"]["status"], "cold");
            assert_eq!(data["settings"]["schedule_enabled"], "true");
            assert_eq!(data["settings"]["slack_webhook_url"], "[redacted]");
        }
        _ => {}
    }
}

#[tokio::test]
async fn degraded_health_is_visible_and_missing_stop_is_an_error() {
    use axum::{Json, Router, http::StatusCode, routing::get};
    for stopped in [json!(false), Value::Null] {
        let stop = stopped.clone();
        let app = Router::new()
            .route(
                "/healthz",
                get(async || {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"status":"degraded","db":"unavailable"})),
                    )
                }),
            )
            .route(
                "/api/config/stop",
                get(async move || Json(json!({"stopped":stop}))),
            )
            .fallback(async || Json(json!({"settings":{}})));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let reply = call_tool(&cookie_client(&base), "get_system_status", json!({})).await;
        task.abort();
        assert_eq!(reply["result"]["isError"], stopped.is_null());
        if stopped.is_boolean() {
            assert_eq!(
                reply["result"]["structuredContent"]["health"]["status"],
                "degraded"
            );
        }
    }
}
