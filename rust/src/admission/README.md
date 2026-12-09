# Configuration admission and Stop

**Key points**

- Admins and operators submit configuration jobs. Signed-in users can read Stop.
- Stop and admission use the same SQLite write lock. A permit requires a live lease, a clear Stop, and an eligible target.
- Admission stores the approved configuration intent. Each permitted attempt records a start and a result in the audit log.

**Detail**

Send a device ID and a `changes` object, or a site ID and a `stages` list, to `POST /api/config-jobs`. The response returns HTTP 202 with `job_id`. Read that job with `GET /api/config-jobs/{id}`.

On `/ws`, Manager sends `topology_update` first. It then sends `job_started` for the latest active configuration job, if one exists. An open connection receives the latest job after a new admission commits. Several commits can share one notification.

The event includes `job_id`, `device_count`, `firmware_names`, `ap_cpe_map`, `device_roles`, `device_parent`, and `bank_mode`. The device maps use IP addresses. Configuration jobs report an empty firmware list and `single` bank mode. A job with zero eligible targets reports a count of zero and empty maps.

Supply `Idempotency-Key` to retry admission safely. While Stop is clear, the same actor and intent return the original job ID. A changed intent returns HTTP 409. To check an uncertain result, send the same header to `GET /api/config-jobs`. Requests without a key can create multiple jobs.

An admin sets Stop with `POST /api/config/stop` and a `reason`. Repeated calls preserve the first actor, reason, and UTC timestamp. Read the current state with `GET /api/config/stop`. To clear Stop, send `{"stopped":false}` to the same POST endpoint. Held jobs stay held. While Stop is set, submissions return HTTP 409. A committed permit can finish after Stop. A job with zero eligible targets cannot receive a permit.

The first failed attempt closes its dispatch window and blocks permits in later windows until an admin resolves the hold. The hold survives restart. Every permit requires a scheduled claim. Manager checks the persisted schedule when it grants a permit and enforces the earlier of the claim and current cutoffs.

As an admin, call `GET /api/config/failure-hold` to read the oldest unresolved hold, or `null` when all holds are resolved. The hold includes its ID, window start date, job ID, device ID, and failure code. The failure time and cutoff are UTC Unix milliseconds.

After checking the failed device, send `POST /api/config/failure-hold/{id}/resolve` with no body. HTTP 204 confirms resolution, including a retry for the same hold. HTTP 404 means the hold ID does not exist. Manager records `failure_hold.resolved` in the audit log. The failed window stays closed. Later windows can grant permits once all holds are resolved and the other permit checks pass.
