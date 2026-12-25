# Configuration preview API

## Request

**Key points.** Send a draft to `POST /api/config-jobs/preview`. Use an
administrator session and the Manager origin.

**Detail**

Send a scope, an apply method, and one of `standard` or `template`.
Use the [standards scope IDs](../standards/README.md#scope-and-state).
Use a method name of up to 64 ASCII letters, digits, underscores, periods, or
hyphens. The method selects the capability evidence.

This example previews a standard for AP 12 and its CPEs.

```json
{
  "scope": {"level": "ap", "id": "12"},
  "apply_method": "live",
  "standard": {"channel": 11}
}
```

For a template, replace `standard` with
`"template": {"fields": {"channel": 11}}`. Preview validates rendered template
payloads. The caller resolves template variables before sending the request.
The deferred template slice will add Manager-side resolution from inventory or
draft input. See [#1162](https://github.com/sixtyops/manager/issues/1162).
Both forms use the [same field schema](../standards/capability/README.md#drafts).
Pass exact secret store references in supported fields. Manager checks that each
version is verified and usable.

## Response

**Key points.** Preview reads one SQLite snapshot. It writes no records and
makes no device calls. Retry the preview after the draft or inventory changes.

**Detail**

- A schema error returns HTTP 400 with `state: "invalid"` and a value-free
  `schema_errors` message. The window is null and target lists are empty.
- A valid draft returns HTTP 200. The `targets` array gives the inventory ID,
  vendor, model, firmware, apply method, class, and hold state for each target.
  The `capability_gaps` array gives the same identity with gap reasons.
  Responses omit field values and secret references.
- `change_class` reports the highest target class. A plan with no matching
  targets or any Unknown target is `held`. An eligible plan requires evidence
  for every target and grants no approval or permit.
- `blast_radius` gives `ap_ids`, `cpe_count`, `offline_cpe_ids`, and
  `unknown_cpe_ids`. It includes each targeted AP, each targeted CPE's parent,
  and all CPEs under targeted APs. Each CPE counts once. A current failed
  observation counts as offline. A stale or missing observation counts as unknown.
- `window` forecasts the configured maintenance schedule. It reports
  `disabled`, `unknown`, `active`, or `next`. Active and next windows include
  the local start date and the UTC cutoff in milliseconds. A next window
  includes its UTC start in milliseconds. An unresolved automatic time zone
  gives `unknown`. The calendar forecast grants no window admission.

Preview overlays fields at the submitted scope. It checks effective fields
and the values they override at broader scopes. A CPE uses its own vendor,
model, and site, plus its parent's AP and AP group scopes.

Preview uses firmware from the last successful poll for 180 seconds.
Missing or expired firmware returns `firmware: null` and holds the target.
The evidence table is empty, so every target remains `Unknown`. A storage
failure returns HTTP 503. The completion trace includes the class and the
administrator request ID. It omits draft data.

## Approval

Send `{"draft": <preview request>, "proof": <preview proof>}` to
`POST /api/config-jobs/approve` with an administrator session, the Manager
origin, and an `Idempotency-Key`. Use the same draft and key to retry an
uncertain response. Read the job through `GET /api/config-jobs` with the
same key.

An eligible preview can return a proof for its forecast window. The proof
binds the administrator, normalized draft, targets, topology, standards
revisions, capability evidence, class, and window. Restart Manager, restore
data, or change a bound input, and the administrator must preview again.

An Unknown draft returns HTTP 422 with `change_class: "Unknown"`. A missing,
expired, or stale proof for an eligible draft returns HTTP 409. Stop also
returns HTTP 409. An approval can create one job for targets in one site.
Manager stores the approved revision with the job in a versioned envelope.
It records the audit in the same transaction. A restore clears approvals.
An unsupported envelope version cannot pass dispatch revalidation. The
shipped production capability evidence table is currently empty
(`rust/src/standards/capability/mod.rs`), so real targets stay `Unknown` until
bench-verified apply evidence is wired. Unit tests use fixture profiles
(including `TNA-303L-65` for NTP, remote syslog, and SNMP).

Before each dispatch, the executor recomputes the plan under the permit
transaction. A missing approval or a changed revision holds the job. A closed
window defers dispatch. Recovery can still read back an outstanding attempt
after the approval expires or the window closes.

## Run an approved job

Send `POST /api/config-jobs/{id}/run` with an administrator session after
arming the approved plan with a hardware key. The worker checks the active
maintenance window, current approval, Global Stop, and hardware grant before
dispatch. It saves an encrypted pre-write snapshot, validates the full document
with `?dry_run=true`, applies the document, and verifies the full readback.

The route returns HTTP 200 when the job completes. It returns HTTP 409 when
the job is unarmed, stopped, held, or outside an active window. A refused run
does not send a config POST to the device.
