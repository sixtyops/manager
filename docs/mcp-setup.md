# Manager MCP server setup

**Key points**

- Run `sixtyops-manager mcp` to start a thin stdio MCP server.
- The server reads Manager over its public HTTP API only.
- The server never opens the Manager database and never contacts a radio.
- Every tool is read-only or planning-only.
- Radio writes always require physical Hardware YubiKey Arming by a named human operator.
- Global Stop always applies.

## Detail

### Start the server

Configure your MCP client to run the Manager binary with the `mcp` argument:

```bash
sixtyops-manager mcp
```

The server speaks MCP JSON-RPC 2.0 over stdio. It answers `initialize`, `notifications/initialized`, `ping`, `tools/list`, `tools/call`, `prompts/list`, and `prompts/get`.

### Environment variables

Set these variables in the MCP client configuration, not in tool arguments:

| Variable | Required | Purpose |
| --- | --- | --- |
| `MANAGER_URL` | Yes | Manager base URL, for example `https://manager.example.com` or `http://127.0.0.1:8000`. |
| `MANAGER_SESSION_COOKIE` | No | Existing `session_id` cookie value or full session cookie header. |
| `MANAGER_USERNAME` and `MANAGER_PASSWORD` | No | Named human account. The server signs in at `POST /login`, reuses the session, and signs in once more to retry once if Manager returns `401 Unauthorized` for an expired session cookie. |

Never pass credentials, tokens, or cookies as MCP tool arguments. The server refuses credential-shaped arguments. The server also scrubs secret values from Manager responses before it returns them.

### Client examples

Claude Desktop and Cursor use the same `mcpServers` shape:

```json
{
  "mcpServers": {
    "sixtyops-manager": {
      "command": "sixtyops-manager",
      "args": ["mcp"],
      "env": {
        "MANAGER_URL": "https://manager.example.com",
        "MANAGER_USERNAME": "operator.user",
        "MANAGER_PASSWORD": "set-this-in-your-local-client-config"
      }
    }
  }
}
```

For Codex and Antigravity, add an equivalent stdio server entry with the same command, arguments, and environment variables in that client's MCP configuration.

### Tools

| Tool | Manager route | Effect |
| --- | --- | --- |
| `list_devices` | `GET /api/aps`, `GET /api/cpes` | Lists APs and CPEs. Read-only. |
| `list_sites` | `GET /api/sites` | Lists sites. Read-only. |
| `get_device_backup_latest` | `GET /api/configs/{ip}/latest` | Reads the latest scrubbed config backup for one device by IP. Read-only. |
| `get_standards` | `GET /api/standards` | Reads standards at one scope. Defaults to `global:all`. Read-only. |
| `get_standards_drift` | `GET /api/standards/drift` | Reads expected values against device backups. Read-only. |
| `get_audit_verify` | `GET /api/audit/verify` | Verifies the armed-grant audit chain. Read-only. |
| `preview_standard` | `POST /api/config-jobs/preview` | Shows targets, capability gaps, blast radius, and window. Never executes a write. |
| `create_standard_draft` | `POST /api/standards` | Saves a config standard definition in Manager for drift tracking and previewing. It takes effect as a saved standard in Manager, and never pushes changes to any radio and never arms a grant. Radio changes always require separate preview, approval, and physical Hardware YubiKey Arming. |

There are no write-execution tools. Unknown tools, prompts, and methods return JSON-RPC errors.

### Read-only operational tools

These tools use fixed GET routes. Pass `{}` for tools with no arguments.

| Tool | Arguments | Result |
| --- | --- | --- |
| `get_topology` | None | Sites and devices with parent links, hostnames, firmware and last errors. |
| `get_firmware_targets` | None | Pinned targets, stable and beta releases, and rollout overview. |
| `get_firmware_live` | None | Active work, progress and recent results. |
| `list_firmware_rollouts` | None | Current and past rollouts. |
| `get_firmware_rollout` | Required `id` (positive integer) | One rollout with device and arming evidence. |
| `get_next_window` | None | Current or next firmware window and cutoff. |
| `get_system_status` | None | Health, weather, scrubbed settings and Global Stop state. |
| `list_device_backups` | Required `ip` (IP address string), optional `limit` (1 to 500) and `offset` | Backup history and timestamps. |
| `list_audit_events` | Optional `limit` (1 to 100) and `offset` | Audit events, newest first. |

Use integers for `limit` and `offset`. The offset counts rows to skip
(0 to 4294967295). For `get_system_status`, use a `MANAGER_URL` that lets
the MCP client reach `/healthz` under the [deployment rules](deployment.md).

### Prompts

- `suggest_standards_from_fleet` tells the connected agent to call `list_sites`, `list_devices`, `get_device_backup_latest`, `get_standards`, and `get_standards_drift`. It guides the agent to spot non-default values such as syslog server IPs, NTP servers, client isolation, Tachyon rogue DHCP filtering and max bridge table entries, Cambium CPE DHCP options, and SNMP locations and baselines. It then suggests pointing Manager's own off-box RFC 5424 audit syslog (`MANAGER_AUDIT_SYSLOG_ADDR`) at the fleet syslog collector, and drafting Global, Vendor, or Site standards with `create_standard_draft`, which saves a config standard definition in Manager (`POST /api/standards`) for drift tracking and previewing, takes effect as a saved standard in Manager, and never pushes changes to any radio, plus `preview_standard` blast radius before the operator approves and arms. Radio changes always require separate preview, approval, and physical Hardware YubiKey Arming.
- `onboard_wisp_fleet` guides a new WISP admin through Frictionless Human Setup: create a named human account, register a hardware YubiKey, add radios with only IP, username, and password, confirm TLS certificate pins, let Manager auto-discover vendor, model, role, and SNMP Site, and then run `suggest_standards_from_fleet`.

### Security boundary

- No direct database access.
- No direct radio contact.
- No un-armed writes and no arming bypass.
- Credentials come from environment variables only and never appear in tool arguments, responses, or errors.
- The operator reviews every draft, checks every preview blast radius, and arms fleet writes with a physical Hardware YubiKey touch. Global Stop can halt the rollout at any time.
