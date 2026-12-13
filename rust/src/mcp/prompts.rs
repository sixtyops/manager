//! Built-in MCP prompts for fleet config hinting and operator onboarding.
//!
//! Prompt text guides the connected agent's reasoning. This server does no
//! static vendor-default diffing: the agent reads real fleet backups through
//! the read-only tools and summarizes consensus in plain English.

use serde_json::{Value, json};

/// Names of the built-in prompts, in list order.
pub const PROMPT_NAMES: [&str; 2] = ["suggest_standards_from_fleet", "onboard_wisp_fleet"];

const SAFETY: &str = "Safety boundary: read and plan only. Never write to a radio, \
never execute a config job, and never arm a grant from this prompt. Radio writes \
always require physical Hardware YubiKey Arming by a named human operator bound \
to the exact previewed plan and window, and they respect Global Stop. Show the \
operator every proposed change and its blast radius before the operator approves \
and arms anything.";

/// `prompts/list` entries for the built-in prompts.
#[must_use]
pub fn prompt_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "suggest_standards_from_fleet",
            "description": "Inspect newly added devices, spot the non-default values the fleet already prefers, and draft syslog and baseline standards for the operator to review, preview, and arm.",
            "arguments": []
        }),
        json!({
            "name": "onboard_wisp_fleet",
            "description": "Walk a new WISP admin through Frictionless Human Setup: named account, hardware YubiKey, radios added with IP and credentials only, TLS pin confirmation, auto-discovery, then fleet standards suggestions.",
            "arguments": []
        }),
    ]
}

/// Build one `prompts/get` result, or `None` for an unknown prompt name.
#[must_use]
pub fn get_prompt(name: &str) -> Option<Value> {
    let text = match name {
        "suggest_standards_from_fleet" => suggest_standards_from_fleet(),
        "onboard_wisp_fleet" => onboard_wisp_fleet(),
        _ => return None,
    };
    Some(json!({
        "description": prompt_definitions()
            .into_iter()
            .find(|entry| entry["name"] == name)
            .and_then(|entry| entry["description"].as_str().map(ToOwned::to_owned))
            .unwrap_or_default(),
        "messages": [{
            "role": "user",
            "content": { "type": "text", "text": text }
        }]
    }))
}

fn suggest_standards_from_fleet() -> String {
    format!(
        "You are helping the operator turn a fleet's existing habits into explicit \
Manager standards. Work only through the MCP tools. Reason from the evidence you \
read; do not guess vendor defaults.\n\n\
Gather evidence, in this order:\n\
1. Call list_sites to learn the site names and IDs.\n\
2. Call list_devices to inventory every AP and CPE, with vendor, model, role, \
site, and IP.\n\
3. For each newly added device, call get_device_backup_latest with that device's \
IP to read its latest scrubbed config backup.\n\
4. Call get_standards for global:all and for each relevant site scope to see \
which standards already exist.\n\
5. Call get_standards_drift to see where current backups already differ from \
saved standards.\n\n\
Spot non-default preferred values the fleet already runs. Pay special attention \
to: syslog server IPs; NTP servers; client isolation settings; Tachyon rogue \
DHCP filtering and max bridge table entries; Cambium CPE DHCP options; and SNMP \
locations and community baselines. For each area, summarize in plain English \
which value most devices agree on (the consensus), which devices are outliers, \
and how much evidence backs the consensus. Call out small samples honestly: \
consensus from two devices is a hint, not a standard.\n\n\
Then offer the operator two concrete next steps:\n\
1. Point Manager's own off-box RFC 5424 audit syslog at the fleet's existing \
syslog collector: suggest setting MANAGER_AUDIT_SYSLOG_ADDR to the consensus \
syslog server IP and port you found (for example udp://<collector-ip>:514), so \
Manager audit events flow to the same collector the radios already use.\n\
2. Draft Global, Vendor, or Site standards from the consensus values. Use \
create_standard_draft to save a config standard definition in Manager \
(POST /api/standards) for drift tracking and previewing. It takes effect \
as a saved standard in Manager, and it never pushes changes to any radio. \
Then use preview_standard to show the exact blast radius (target devices, \
held devices, capability gaps, and window) for every draft. Radio changes \
always require separate preview, approval, and physical Hardware YubiKey \
Arming. Never execute a write from this prompt.\n\n\
End by listing: the consensus value for each area, the outliers, the drafts you \
saved, and the preview blast radius for each draft. Wait for the operator to \
approve, preview, and arm with their hardware YubiKey. {SAFETY}"
    )
}

fn onboard_wisp_fleet() -> String {
    format!(
        "You are guiding a new WISP admin through Frictionless Human Setup in \
SixtyOps Manager. Take one step at a time, explain what happens next, and stop \
where the admin must act physically. {SAFETY}\n\n\
Step 1 — Create a named human account. Manager blocks shared accounts so that \
every approval names a real person. Have the admin create their own named \
account in the Manager web UI. Never ask the admin to paste a password into \
this chat, and never accept credentials as MCP tool arguments.\n\n\
Step 2 — Register a hardware YubiKey. In the Manager UI, register the admin's \
own hardware YubiKey (FIDO2/WebAuthn). Explain that fleet writes later require \
a physical touch on this key, bound to the exact previewed plan and window, \
and that Global Stop can halt the rollout.\n\n\
Step 3 — Add radios with only IP, username, and password. For each radio, the \
admin enters exactly three things in Manager: the IP address, the username, \
and the password. Manager handles the rest.\n\n\
Step 4 — Confirm TLS certificate pins. When Manager first connects, it shows \
the certificate pin for the radio. Have the admin confirm the pin matches the \
device in front of them before trusting it.\n\n\
Step 5 — Let Manager auto-discover the rest. Manager discovers vendor, model, \
role, and SNMP Site for each radio on its own. The admin should not have to \
classify devices by hand.\n\n\
Step 6 — Propose syslog and baseline standards. Run the \
suggest_standards_from_fleet prompt: inspect sites, devices, and the latest \
scrubbed backups, spot consensus values such as syslog server IPs, NTP, client \
isolation, Tachyon rogue DHCP filtering, Cambium CPE DHCP options, and SNMP \
baselines, then save each standard with create_standard_draft, which saves a \
config standard definition in Manager (POST /api/standards) for drift tracking \
and previewing, takes effect as a saved standard in Manager, and never pushes \
changes to any radio. Show each blast radius with preview_standard. Radio \
changes always require separate preview, approval, and physical Hardware \
YubiKey Arming. The admin reviews, approves, and arms with their hardware \
YubiKey.\n\n\
Close by summarizing what is connected, what standards were drafted, and which \
physical actions the admin still owns."
    )
}
