//! Operational readouts use only fixed Manager GET routes.

use serde_json::{Map, Value, json};

use super::{
    client::ManagerClient,
    tools::{SAFETY, ToolResult, paging_schema, query_string},
};

pub(super) enum Readout {
    Get(&'static str),
    Targets,
    Rollout,
    Status,
    Backups,
    Audit,
}

pub(super) const READOUTS: &[(&str, &str, Readout)] = &[
    (
        "get_topology",
        "Read sites, routers, switches, APs and CPEs with parent links, hostnames, firmware and last errors.",
        Readout::Get("/api/topology"),
    ),
    (
        "get_firmware_targets",
        "Read pinned targets, stable and beta releases, and the rollout overview.",
        Readout::Targets,
    ),
    (
        "get_firmware_live",
        "Read active firmware work, progress and recent results.",
        Readout::Get("/api/firmware/live"),
    ),
    (
        "list_firmware_rollouts",
        "List current and historical firmware rollouts.",
        Readout::Get("/api/firmware/rollouts"),
    ),
    (
        "get_firmware_rollout",
        "Read one firmware rollout with device and arming evidence.",
        Readout::Rollout,
    ),
    (
        "get_next_window",
        "Read the current or next firmware window and cutoff.",
        Readout::Get("/api/firmware/next-window"),
    ),
    (
        "get_system_status",
        "Read Manager health, weather, scrubbed settings and Global Stop.",
        Readout::Status,
    ),
    (
        "list_device_backups",
        "List config backup timestamps and history for a device IP.",
        Readout::Backups,
    ),
    (
        "list_audit_events",
        "List recent audit events, newest first.",
        Readout::Audit,
    ),
];

pub(super) fn definitions() -> impl Iterator<Item = Value> {
    READOUTS.iter().map(|(name, description, readout)| {
        let mut properties = Map::new();
        let mut required = Vec::new();
        match readout {
            Readout::Rollout => {
                properties.insert("id".into(), json!({"type":"integer","minimum":1}));
                required.push("id");
            }
            Readout::Backups => {
                properties = paging_schema();
                properties.insert("ip".into(), json!({"type":"string","description":"Device IP address."}));
                required.push("ip");
            }
            Readout::Audit => {
                properties = paging_schema();
                properties["limit"]["maximum"] = json!(100);
            }
            _ => {}
        }
        json!({
            "name": name,
            "description": format!("{description} {SAFETY}"),
            "inputSchema": {"type":"object","properties":properties,"required":required,"additionalProperties":false}
        })
    })
}

pub(super) fn ip_segment(args: &Map<String, Value>) -> ToolResult<String> {
    let ip: std::net::IpAddr = args
        .get("ip")
        .or_else(|| args.get("device_ip"))
        .and_then(Value::as_str)
        .ok_or("ip is required.")?
        .trim()
        .parse()
        .map_err(|_| "ip must be a valid IP address.")?;
    Ok(ip.to_canonical().to_string().replace(':', "%3A"))
}

fn page(args: &Map<String, Value>, max: u64) -> ToolResult<String> {
    let number = |key: &str, min, max| {
        args.get(key)
            .map(|v| {
                v.as_u64()
                    .filter(|n| (min..=max).contains(n))
                    .map(|n| n.to_string())
                    .ok_or_else(|| format!("{key} must be an integer between {min} and {max}."))
            })
            .transpose()
    };
    Ok(query_string(&[
        ("limit", number("limit", 1, max)?),
        ("offset", number("offset", 0, u64::from(u32::MAX))?),
    ]))
}

async fn get(client: &ManagerClient, path: &str) -> ToolResult<Value> {
    client
        .call(reqwest::Method::GET, path, None)
        .await
        .map_err(|error| error.0)
}

async fn targets(client: &ManagerClient) -> ToolResult<Value> {
    let mut catalog = get(client, "/api/firmware/releases").await?;
    let families = catalog
        .get_mut("families")
        .and_then(Value::as_array_mut)
        .ok_or("Manager returned an invalid release catalog.")?;
    for family in families.iter_mut().filter_map(Value::as_object_mut) {
        // Manager orders each family's releases by descending vendor version.
        let beta = family
            .get("releases")
            .and_then(Value::as_array)
            .and_then(|images| images.iter().find(|image| image["channel"] == "beta"))
            .cloned()
            .unwrap_or(Value::Null);
        family.entry("latest_beta").or_insert(beta);
    }
    catalog["overview"] = get(client, "/api/firmware/overview").await?;
    Ok(catalog)
}

impl Readout {
    pub(super) async fn run(
        &self,
        client: &ManagerClient,
        args: &Map<String, Value>,
    ) -> ToolResult<Value> {
        match self {
            Self::Get(path) => get(client, path).await,
            Self::Targets => targets(client).await,
            Self::Rollout => {
                let id = args
                    .get("id")
                    .and_then(Value::as_i64)
                    .filter(|id| *id > 0)
                    .ok_or("id must be a positive rollout number.")?;
                get(
                    client,
                    &format!("/api/firmware/rollouts/{id}?include_evidence=true"),
                )
                .await
            }
            Self::Status => {
                let health = get(client, "/healthz").await?;
                let weather = get(client, "/api/weather/status").await?;
                let mut status = get(client, "/api/settings").await?;
                let global_stop = get(client, "/api/config/stop").await?;
                if !status["settings"].is_object() || !global_stop["stopped"].is_boolean() {
                    return Err("Manager returned incomplete settings or Global Stop state.".into());
                }
                status["health"] = health;
                status["weather"] = weather;
                status["global_stop"] = global_stop;
                Ok(status)
            }
            Self::Backups => {
                let ip = ip_segment(args)?;
                get(client, &format!("/api/configs/{ip}{}", page(args, 500)?)).await
            }
            Self::Audit => get(client, &format!("/api/audit{}", page(args, 100)?)).await,
        }
    }
}
