# Configuration admission and Stop

**Key points**

- Admins and operators submit configuration jobs. Signed-in users can read Stop.
- Stop and admission use the same SQLite write lock. A permit requires a live lease, a clear Stop, and an eligible target.
- Admins can read both audit endpoints.

**Detail**

Send a device ID and a `changes` object, or a site ID and a `stages` list, to `POST /api/config-jobs`. The response returns HTTP 202 with `job_id`. Read that job with `GET /api/config-jobs/{id}`.

Supply `Idempotency-Key` to retry admission safely. While Stop is clear, the same actor and intent return the original job ID. A changed intent returns HTTP 409. To check an uncertain result, send the same header to `GET /api/config-jobs`. Requests without a key can create multiple jobs.

An admin sets Stop with `POST /api/config/stop` and a `reason`. Repeated calls preserve the first actor, reason, and UTC timestamp. Read the current state with `GET /api/config/stop`. To clear Stop, send `{"stopped":false}` to the same POST endpoint. Held jobs stay held. While Stop is set, submissions return HTTP 409. A committed permit can finish after Stop. A job with zero eligible targets cannot receive a permit.

Read audit entries with `GET /api/audit` or `GET /api/audit-log`. Both accept `limit`, `offset`, `action`, and `username`. A page contains at most 100 entries with the newest entries first. The responses omit raw audit details and request data.
