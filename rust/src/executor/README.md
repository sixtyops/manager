# Configuration executor

`GET /api/config-jobs/{id}` returns the job ID and state. If a permit has
committed, the response also includes `attempt`, with its audit ID and state.
An unresolved attempt has state `recovery_pending`. A resolved attempt shows
`succeeded`, `failed`, or `no_effect`. The response omits device values and
credentials.

`POST /api/config-jobs/{id}/cancel` returns 204 for the submitter or an
administrator. The same caller can retry the request. Before a permit commits,
cancel releases the claim and sets the public job state to `cancelled`. After
the permit commits, status includes `cancel_requested: true` until recovery
resolves the attempt. Cancel stops all remaining targets.

SQLite serializes the permit, Stop, cancel, and restore activation. A permit
reserves the AP, including its CPEs, until a fenced outcome commits. A new permit
requires a scheduled claim in the current window and matching approval, target,
lease, and restore epoch. Start audit and attempt storage commit together.
Database restore refuses unresolved attempts in the running service and in the
source backup. Activation clears terminal attempt records and keeps the audit.

This slice has no dispatch worker or vendor write adapter.
