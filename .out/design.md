# CPE update now preview design

## Key points

- **Write boundaries:** The preview has none. It reads Manager database rows only and never connects to a radio.
- **States:** Request validation, stored device/artifact lookup, eligible preview, or rejected preview.
- **Fail-closed rule:** Reject missing, unsupported, or ineligible stored data. The attempt path rechecks the live running version; a mismatch returns conflict and asks the admin to preview and arm again.

## Detail

The admin preview derives the running version, target version, model, and window key from stored Manager data. It computes the digest with the same `plan_digest()` function as attempt creation. The CPE row action shows the target and downtime consequence, then calls `armPlan()` with the preview digest and window key before posting the attempt. Cancel sends no request. Show attempt success or failure beside the row action.
