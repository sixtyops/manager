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
Pass exact B6 secret references in supported fields. Manager checks that each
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

This build has no stored firmware observation and returns `firmware: null`.
The evidence table is empty, so every target remains `Unknown`. A storage
failure returns HTTP 503. The completion trace includes the class and the
administrator request ID. It omits draft data.
