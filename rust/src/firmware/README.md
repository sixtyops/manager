# Firmware artifacts

Administrators and operators can upload. Approval and eligibility require an
administrator session. POST requests also require the Manager origin. These
routes make no device calls.

| Route | Input | Success |
| --- | --- | --- |
| POST `/api/upload-firmware` | Multipart fields `file` and `sha256` | 200 with `filename`, `size` in bytes and lowercase hex `sha256` |
| POST `/api/firmware/approve` | JSON fields `sha256`, `vendor`, `model`, `running_version` and `target_version` | 200 with `approved: true` |
| GET `/api/firmware/eligibility` | Query parameters with the same fields as approval | 200 with `eligible: true` or `eligible: false` |

Pass full versions in `major.minor.patch.build` form. For example, an admin can
approve `tna-30x-1.15.1-r55177.bin` for vendor `tachyon`, model `TNA-301`,
running version `1.12.3.55002`, and target version `1.15.1.55177`.
The filename must match the model's image family and target version.
The digest identifies the exact bytes. Approval applies to one model and
one version pair. The current evidence covers TNA-301 and TNA-303X with
the TNA-30x image family. Other vendors and models remain ineligible.

Eligibility checks the supplied facts and local artifact. A future firmware
job must read the device's identity and running version again before it
uses this decision. Upload and approval retries for the same input leave one
record and one audit entry per action.

Manager stores blobs in the private `<db_path>.firmware` directory. Uploads
have a 500 MiB file limit and a 30-second body deadline. The directory holds
up to 4 GiB and 4,096 installed blobs, plus one temporary upload. Manager accepts one firmware file operation at
a time and removes abandoned staging files at startup. Committed blobs
remain available to earlier database backups.

Database backups include metadata and approvals. Preserve the blob directory
with the database backups to restore eligibility on a different server.
An absent or changed blob makes the image ineligible.
