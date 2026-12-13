//! The eight read-only and planning MCP tools and their handlers.

use serde_json::{Map, Value, json};

use super::client::{ManagerClient, is_sensitive_key};

pub(crate) const SAFETY: &str = "Read-only or planning only. This tool never writes to a radio, \
never executes a config job, and never arms a grant. Radio writes always require \
physical Hardware YubiKey Arming by a named human operator bound to the exact \
previewed plan and window, and they respect Global Stop.";

/// Return a tool error message. The caller wraps it as an MCP `isError` result.
pub(crate) type ToolResult<T> = Result<T, String>;

fn arg_string(args: &Map<String, Value>, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(ToOwned::to_owned)
}

fn arg_i64(args: &Map<String, Value>, key: &str) -> Option<i64> {
    args.get(key).and_then(Value::as_i64)
}

/// Build a query string from present arguments. Unknown argument types are dropped.
fn query_string(params: &[(&str, Option<String>)]) -> String {
    let mut pairs = Vec::new();
    for (key, value) in params {
        if let Some(value) = value {
            pairs.push(format!(
                "{key}={}",
                url::form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>()
            ));
        }
    }
    if pairs.is_empty() {
        String::new()
    } else {
        format!("?{}", pairs.join("&"))
    }
}

/// Accept a scope as `{level, id}` or as a `"level:id"` string and return the object form.
fn scope_object(args: &Map<String, Value>) -> ToolResult<Value> {
    match args.get("scope") {
        Some(Value::Object(scope)) => {
            let level = scope
                .get("level")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or("scope.level is required.")?;
            let id = scope
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or("scope.id is required.")?;
            Ok(json!({ "level": level, "id": id }))
        }
        Some(Value::String(text)) => {
            let (level, id) = text
                .split_once(':')
                .ok_or("scope must look like level:id, for example global:all.")?;
            if level.is_empty() || id.is_empty() {
                return Err("scope must look like level:id, for example global:all.".into());
            }
            Ok(json!({ "level": level, "id": id }))
        }
        _ => Err("scope is required, as {level, id} or level:id.".into()),
    }
}

fn scope_schema() -> Value {
    json!({
        "oneOf": [
            {
                "type": "object",
                "properties": {
                    "level": {"type": "string", "description": "global, vendor, model, site, ap_group, ap, or cpe"},
                    "id": {"type": "string", "description": "all for global, vendor name, vendor:model, or numeric site or device ID"}
                },
                "required": ["level", "id"],
                "additionalProperties": false
            },
            {"type": "string", "description": "Combined level:id form, for example global:all or site:12"}
        ]
    })
}

fn paging_schema() -> Map<String, Value> {
    Map::from_iter([
        (
            "limit".to_owned(),
            json!({"type": "integer", "minimum": 1, "maximum": 500, "description": "Maximum rows to return."}),
        ),
        (
            "offset".to_owned(),
            json!({"type": "integer", "minimum": 0, "description": "Rows to skip."}),
        ),
    ])
}

/// The eight read-only and planning tools, in a stable order.
pub(crate) fn tool_definitions() -> Vec<Value> {
    let mut devices_props = paging_schema();
    devices_props.insert(
        "site_id".to_owned(),
        json!({"type": "integer", "description": "Only return devices at this site."}),
    );
    vec![
        json!({
            "name": "list_devices",
            "description": format!("List APs and CPEs registered in Manager. {SAFETY}"),
            "inputSchema": {"type": "object", "properties": devices_props, "additionalProperties": false}
        }),
        json!({
            "name": "list_sites",
            "description": format!("List sites registered in Manager. {SAFETY}"),
            "inputSchema": {"type": "object", "properties": paging_schema(), "additionalProperties": false}
        }),
        json!({
            "name": "get_device_backup_latest",
            "description": format!("Read the latest scrubbed config backup for one device by IP address. The backup is already scrubbed by Manager. {SAFETY}"),
            "inputSchema": {
                "type": "object",
                "properties": {"ip": {"type": "string", "description": "Device IP address, for example 192.0.2.10"}},
                "required": ["ip"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_standards",
            "description": format!("Read the standards that apply at one scope. Defaults to global:all. {SAFETY}"),
            "inputSchema": {
                "type": "object",
                "properties": {"scope": {"type": "string", "description": "Scope as level:id, for example global:all or site:12. Defaults to global:all."}},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_standards_drift",
            "description": format!("Read fleet compliance drift: expected standard values against each device backup, with compliant, drift, or unknown status. {SAFETY}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": {"type": "integer"},
                    "vendor": {"type": "string"},
                    "status": {"type": "string", "enum": ["compliant", "drift", "unknown", "all"]},
                    "limit": {"type": "integer", "minimum": 1},
                    "offset": {"type": "integer", "minimum": 0},
                    "max_age_seconds": {"type": "integer", "minimum": 0}
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_audit_verify",
            "description": format!("Verify the armed-grant audit chain in Manager. {SAFETY}"),
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }),
        json!({
            "name": "preview_standard",
            "description": format!("Preview a standard draft with POST /api/config-jobs/preview and show its exact blast radius: targets, capability gaps, and window. This never executes a write. {SAFETY}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scope": scope_schema(),
                    "apply_method": {"type": "string", "description": "Apply method name Manager recognizes for this change class."},
                    "standard": {"type": "object", "description": "Standard fields object, for example {\"ntp_server\": \"192.0.2.20\"}."},
                    "template": {"type": "object", "description": "Alternative template draft with a fields object. Send either standard or template, not both."}
                },
                "required": ["scope", "apply_method"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "create_standard_draft",
            "description": format!("Save a config standard definition in Manager with POST /api/standards for drift tracking and previewing. It takes effect as a saved standard in Manager, and never pushes changes to any radio and never arms a grant. Radio changes always require separate preview, approval, and physical Hardware YubiKey Arming. Show the operator the saved scope and fields, then preview the blast radius before any approval. {SAFETY}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scope": scope_schema(),
                    "fields": {"type": "object", "description": "Standard fields to save, for example {\"syslog_server\": \"192.0.2.99\"}."}
                },
                "required": ["scope", "fields"],
                "additionalProperties": false
            }
        }),
    ]
}

async fn list_devices_tool(client: &ManagerClient, args: &Map<String, Value>) -> ToolResult<Value> {
    let query = query_string(&[
        ("limit", arg_i64(args, "limit").map(|v| v.to_string())),
        ("offset", arg_i64(args, "offset").map(|v| v.to_string())),
        ("site_id", arg_i64(args, "site_id").map(|v| v.to_string())),
    ]);
    let aps = client
        .call(reqwest::Method::GET, &format!("/api/aps{query}"), None)
        .await
        .map_err(|error| error.0)?;
    let cpes = client
        .call(reqwest::Method::GET, &format!("/api/cpes{query}"), None)
        .await
        .map_err(|error| error.0)?;
    Ok(json!({
        "aps": aps.get("aps").cloned().unwrap_or(aps),
        "cpes": cpes.get("cpes").cloned().unwrap_or(cpes),
    }))
}

async fn preview_standard_tool(
    client: &ManagerClient,
    args: &Map<String, Value>,
) -> ToolResult<Value> {
    let scope = scope_object(args)?;
    let apply_method = arg_string(args, "apply_method")
        .filter(|value| !value.trim().is_empty())
        .ok_or("apply_method is required.")?;
    let mut body = json!({
        "scope": scope,
        "apply_method": apply_method,
    });
    match (args.get("standard"), args.get("template")) {
        (Some(standard), None) => {
            body["standard"] = standard.clone();
        }
        (None, Some(template)) => {
            body["template"] = template.clone();
        }
        (Some(_), Some(_)) => {
            return Err("Send either standard or template, not both.".into());
        }
        (None, None) => {
            return Err("standard or template is required.".into());
        }
    }
    client
        .call(
            reqwest::Method::POST,
            "/api/config-jobs/preview",
            Some(&body),
        )
        .await
        .map_err(|error| error.0)
}

async fn create_standard_draft_tool(
    client: &ManagerClient,
    args: &Map<String, Value>,
) -> ToolResult<Value> {
    let scope = scope_object(args)?;
    let fields = args
        .get("fields")
        .filter(|value| value.is_object())
        .ok_or("fields must be an object of standard fields.")?
        .clone();
    let body = json!({ "scope": scope, "fields": fields });
    client
        .call(reqwest::Method::POST, "/api/standards", Some(&body))
        .await
        .map_err(|error| error.0)
}

/// Run one tool against the Manager public HTTP API.
pub(crate) async fn dispatch_tool(
    client: &ManagerClient,
    name: &str,
    args: &Map<String, Value>,
) -> ToolResult<Value> {
    match name {
        "list_devices" => list_devices_tool(client, args).await,
        "list_sites" => {
            let query = query_string(&[
                ("limit", arg_i64(args, "limit").map(|v| v.to_string())),
                ("offset", arg_i64(args, "offset").map(|v| v.to_string())),
            ]);
            client
                .call(reqwest::Method::GET, &format!("/api/sites{query}"), None)
                .await
                .map_err(|error| error.0)
        }
        "get_device_backup_latest" => {
            let ip = arg_string(args, "ip")
                .or_else(|| arg_string(args, "device_ip"))
                .ok_or("ip is required.")?;
            let ip: std::net::IpAddr = ip
                .trim()
                .parse()
                .map_err(|_| "ip must be a valid IP address.".to_string())?;
            let ip = ip.to_canonical();
            let ip_segment = ip.to_string().replace(':', "%3A");
            client
                .call(
                    reqwest::Method::GET,
                    &format!("/api/configs/{ip_segment}/latest"),
                    None,
                )
                .await
                .map_err(|error| error.0)
        }
        "get_standards" => {
            let scope = arg_string(args, "scope").unwrap_or_else(|| "global:all".to_owned());
            let query = query_string(&[("scope", Some(scope))]);
            client
                .call(
                    reqwest::Method::GET,
                    &format!("/api/standards{query}"),
                    None,
                )
                .await
                .map_err(|error| error.0)
        }
        "get_standards_drift" => {
            let query = query_string(&[
                (
                    "device_id",
                    arg_i64(args, "device_id").map(|v| v.to_string()),
                ),
                ("vendor", arg_string(args, "vendor")),
                ("status", arg_string(args, "status")),
                ("limit", arg_i64(args, "limit").map(|v| v.to_string())),
                ("offset", arg_i64(args, "offset").map(|v| v.to_string())),
                (
                    "max_age_seconds",
                    arg_i64(args, "max_age_seconds").map(|v| v.to_string()),
                ),
            ]);
            client
                .call(
                    reqwest::Method::GET,
                    &format!("/api/standards/drift{query}"),
                    None,
                )
                .await
                .map_err(|error| error.0)
        }
        "get_audit_verify" => client
            .call(reqwest::Method::GET, "/api/audit/verify", None)
            .await
            .map_err(|error| error.0),
        "preview_standard" => preview_standard_tool(client, args).await,
        "create_standard_draft" => create_standard_draft_tool(client, args).await,
        other => Err(format!("Unknown tool: {other}")),
    }
}

pub(crate) fn tool_names() -> Vec<&'static str> {
    vec![
        "list_devices",
        "list_sites",
        "get_device_backup_latest",
        "get_standards",
        "get_standards_drift",
        "get_audit_verify",
        "preview_standard",
        "create_standard_draft",
    ]
}

fn is_safe_secret_ref(value: &Value) -> bool {
    let Some(map) = value.as_object() else {
        return false;
    };
    !map.is_empty()
        && map.keys().all(|key| key == "id" || key == "version")
        && map
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
}

fn object_has_credential(map: &Map<String, Value>) -> bool {
    map.iter().any(|(key, value)| {
        if key.eq_ignore_ascii_case("secret") && is_safe_secret_ref(value) {
            false
        } else if is_sensitive_key(key)
            || key.eq_ignore_ascii_case("username")
            || key.eq_ignore_ascii_case("user_name")
        {
            true
        } else {
            value_has_credential(value)
        }
    })
}

fn value_has_credential(value: &Value) -> bool {
    match value {
        Value::Object(map) => object_has_credential(map),
        Value::Array(items) => items.iter().any(value_has_credential),
        _ => false,
    }
}

/// Reject credential-shaped tool argument keys at any nesting depth.
/// Credentials come from server environment variables only, never from MCP
/// arguments. The safe secret-reference shape `{"secret": {"id": "...",
/// "version": 1}}` is allowed; it holds a reference, never a raw secret.
pub(crate) fn has_credential_argument(args: &Map<String, Value>) -> bool {
    object_has_credential(args)
}
