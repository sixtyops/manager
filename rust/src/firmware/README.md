# Firmware artifacts

Administrators and operators can upload. Approval and eligibility require an
administrator session. POST requests also require the Manager origin. These
routes make no device calls.

| Route | Input | Success |
| --- | --- | --- |
| POST `/api/upload-firmware` | Multipart fields `file` and `sha256` | 200 with `filename`, `size` in bytes and lowercase hex `sha256` |
| POST `/api/firmware/approve` | JSON fields `sha256`, `vendor`, `model`, `running_version`, `target_version` and optional `allow_downgrade` (default `false`) | 200 with `approved: true` |
| GET `/api/firmware/eligibility` | Query parameters with the same fields as approval | 200 with `eligible: true` or `eligible: false` |

Pass full versions in `major.minor.patch.build` form, or in
`major.minor.patch rev build` form. Manager stores the canonical dotted
form. For example, an admin can
approve `tna-30x-1.15.1-r55177.bin` for vendor `tachyon`, model `TNA-301`,
running version `1.12.3.55002`, and target version `1.15.1.55177`.
The filename must match the model's image family and target version.
The digest identifies the exact bytes. Approval applies to one model and
one version pair. Check `rust/src/devices/registry.rs` (`supports_firmware`)
for the current lab-verified allowlist (`TNA-301`, `TNA-303X`, `TNA-303L-65`,
`ePMP AC`, and `Wave-AP-Micro`). Other models remain ineligible until bench
proof is recorded.

Eligibility checks the supplied facts and local artifact. A future firmware
job must read the device's identity and running version again before it
uses this decision. Upload and approval retries for the same input leave one
record and one audit entry per action.

Each route can return HTTP 429 while another firmware file operation is
active. Wait briefly, then retry the same request. Resend both multipart
fields when retrying an upload.

Manager stores blobs in the private `<db_path>.firmware` directory. Uploads
have a 500 MiB file limit, a small multipart framing budget, and a 30-second
body deadline. The directory holds up to 4 GiB and 4,096 installed blobs,
plus one temporary upload. Manager marks new blobs before it installs them.
The metadata commit clears the marker. After an upload fails or at startup,
Manager reclaims marked blobs that have no committed metadata. Startup also
removes abandoned staging files.

Database backups include image metadata and checksums. Keep the blob
directory with the backups. Restore clears all approvals and upload markers.
An administrator must approve each image again through the API. Manager records each new
approval in the audit log. An absent or changed blob makes an image ineligible.

## Read back an interrupted attempt

The site stays reserved after an interrupted firmware write. An administrator
can send `POST /api/firmware/attempts/{id}/readback` with the Manager origin
and no request body. Manager waits for the boot delay, authenticates using
the approved TLS pin and verified serial, and reads the running version and
boot banks. It sends no device write.

Manager releases the lease only if the running and active bank versions
match the starting or target version. HTTP 200 includes the running version.
The attempt remains failed and the rollout stays held for operator review.
If verification fails, check device connectivity and identity before trying
the readback again.
