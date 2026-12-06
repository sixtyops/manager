# Trusted memory probe observation

## Slice 1. Host preflight and fixture gate

**Key points**

Run a trusted helper on every bench request before stopping the dev service.
Keep fixture responses disabled and freeze the candidate at a host deadline.
The existing memory result still uses the offline acceptance path.

**Detail**

Mount a root-owned static BusyBox executable read-only and run its sleep
applet with the probe's Docker isolation. Resolve the cgroup and read back
the memory and swap limits. Confirm that the freezer reports `frozen 1`.
Reset and read `memory.peak` through one file descriptor. Read both OOM
counters and the host RSS fields. Write `5` to the host process's
`clear_refs`. Require Docker to remove the helper while it is frozen.

Start the candidate with the same isolation and a restricted Unix fixture
socket. The host listens without accepting connections or sending bytes.
At the setup deadline, freeze the whole cgroup and confirm the freeze. Record
the container ID, cgroup path, host PID, and process start time. Keep the
candidate frozen through removal. Candidate output cannot move the deadline
or release fixtures.

### Setup container lifecycle

**Key points**

Use the same journal for the preflight helper and fixture setup, one at a
time. The controller holds its lock for the full request. The trusted hook
inherits the lock so recovery cannot race an interrupted controller's hook.

**Detail**

Journal writes sync `previous.tmp`, replace `previous.json`, and sync the
state directory. The controller syncs the directory again after it removes
`previous.json`.

| State | Write boundary and rule | Recovery action |
| --- | --- | --- |
| No setup record | Check that the reserved name is free. The controller writes the name, image ID, and run ID before it starts the hook. If the lookup or write fails, stop before create. | Start setup only after the name check and journal write succeed. |
| Create did not start | The controller deletes `previous.json` only on a confirmed launch failure or the hook's explicit no-create exit. Fail the request with the dev service running. | Run setup again on the next request. |
| Record written, create unconfirmed | `previous.json` holds the name and run identity before create. Keep that record on timeout, interruption, or invalid create response. An empty name lookup cannot rule out a late create. | Keep the record and block new requests. When Docker reports the name, check the full ID, name, image, and run label. Save the verified ID before removal. |
| Create rejected with no ID | Docker exits with a non-zero status, returns no container ID, and stderr contains a line beginning `Error response from daemon:` that is not a name conflict. Persist this outcome with the pending name. Every other result is unconfirmed. | Clear the pending record only after a later Docker lookup confirms the name is absent. If the lookup fails or finds a container, use the normal identity checks and keep recovery blocked as needed. |
| Create returned an ID | The hook validates the full ID from Docker and saves it to `previous.json` before start or removal. If the write fails, stop without trying removal. | If the ID write did not take effect, use the unconfirmed-create path. If it took effect, use the saved ID. |
| Setup container started or frozen | The hook starts the container, writes the freeze request, and checks the freeze acknowledgement and identity. The saved ID stays in `previous.json`. A failed setup check blocks the request even if cleanup succeeds. | Use the saved ID to recover from an interruption during start, freeze, or a setup check. |
| Removal attempted | Keep the saved ID through `rm -f` and all cleanup checks. Require the removal response to match the ID. The hook also checks the name and the cgroup it resolved, if any. | If the name still exists, validate the identity before retrying removal. If the name is absent, check the saved ID before clearing the record. |
| Docker unavailable or identity differs | A failed lookup, a different container at the reserved name, or the saved ID still present without the reserved name leaves `previous.json` in place. Keep the dev service running. | Retry the checks when Docker is available. Leave a different or renamed container in place and block new requests until the conflict clears. |
| Removal confirmed | After Docker confirms that both the name and ID are absent, the controller deletes `previous.json`. A setup check failure still fails the request after cleanup. | If interrupted before the deletion persists, check both again. Once the record is gone, the next request can proceed. |

## Slice 2. Measured interval and final freeze

**Key points**

Use the host monotonic clock for both fixed deadlines. Candidate output never
changes a deadline or a state transition. Keep the cgroup frozen from the
confirmed final freeze through forced removal. Do not claim a trusted pass
until slice 3 passes.

**Detail**

The setup deadline ends fixture setup. At that deadline, stop fixture
responses, freeze the whole cgroup, and wait for `frozen 1`. While frozen,
verify container, cgroup, and host process identity. Reset `memory.peak` by
writing `0` through the retained descriptor, take the RSS baseline, and write
`5` to `/proc/<pid>/clear_refs`. Read back the reset peak and high-water
fields. Only then arm the fixed measurement deadline, thaw, and enable
responses. The deadline is monotonic and cannot be extended.

During serving, sample host RSS for the sampled maximum. At the fixed deadline,
stop accepting and serving fixture requests, request a cgroup freeze, and wait
for confirmed `frozen 1`. Include freeze latency in the interval peak. Keep the
candidate frozen while reading `memory.peak`, `memory.events` (`oom` and
`oom_kill`), and final host RSS fields. Read `memory.peak` through the same
retained descriptor. Require all counters and identity checks. Fail on early
candidate exit, a missing or invalid counter, a freeze timeout, any increase
in either OOM counter, or an interval peak above the cgroup ceiling. Never
resume the candidate. Remove it forcibly while frozen and confirm removal
before clearing the journal.

Report cgroup memory separately from host RSS. RSS baseline, final value,
sampled maximum, and high-water after `clear_refs=5` are regression evidence
only. The cgroup ceiling enforces the memory bound. Do not compare that ceiling
to an RSS-growth threshold.

### Measured interval state table

| State | Write boundary and rule | Recovery action |
| --- | --- | --- |
| Setup frozen | Require whole-cgroup `frozen 1` and matching container, cgroup, PID, and process start time before any reset. Failure leaves the dev service running. | Keep or recover the saved container identity. Do not enable fixtures. |
| Counters reset and baseline captured | Write `0` to `memory.peak` on the retained descriptor; read it back. Record RSS baseline and reset host high-water with `clear_refs=5`; verify access. Any failure blocks thaw. | Keep the candidate frozen and remove it after identity-safe recovery. |
| Deadline armed | Persist the fixed monotonic deadline before thaw. Candidate output cannot change it. | On interruption, treat the run as failed and recover frozen; never create a new deadline for the same candidate. |
| Thawed and serving | Thaw only after all setup reads succeed; then enable fixture responses. Sample host RSS without changing the deadline. | On early exit, fail and proceed to freeze/removal. Do not restart the candidate. |
| Deadline reached | At the host deadline, stop serving responses and request whole-cgroup freeze. | Continue polling for confirmation only until the bounded freeze timeout. |
| Stop serving | Close or disable fixture service before the freeze request. | Keep service disabled on all failures. |
| Freeze requested | Record the request and wait for the kernel acknowledgement. Deadline includes this latency. | On timeout or read error, fail closed and retain recovery record. |
| Freeze confirmed or timed out | Confirmed means `frozen 1`; timeout is a failed run. No state thaws the candidate again. | During recovery, keep the journal and block new requests if the freeze or identity check fails. Retry before removal. |
| Counters read | While frozen, read `memory.peak` using the retained descriptor, `oom` and `oom_kill`, and final RSS. Require complete, valid values and zero OOM deltas. | Missing, invalid, or nonzero values fail. Preserve evidence and remove while frozen. |
| Candidate created or exited | Confirm the Docker ID, name, image, and run label. The candidate has no running process to freeze. | Use non-forced removal. If Docker rejects it or the state is unclear, keep the journal and block new requests. |
| Removal | Force-remove the exact recorded container while frozen. Keep the journal until Docker confirms the ID and name are absent. | On interruption or Docker error, retain journal and block new requests until identity-safe cleanup completes. |

## Slice 3. Storage verification and acceptance

**Key points**

Require all three slices to pass before publishing a trusted result.

**Detail**

Keep a pre-poll SQLite read transaction open in the candidate. This keeps
the measured snapshots in the write-ahead log (WAL). After the final freeze,
copy the database, WAL and disposable key. Limit the copies to 16 MiB,
32 MiB and 128 bytes, respectively. The verifier uses host libraries and
runs as an unprivileged user. Require the exact set of devices and compare
each decrypted snapshot with the fixture sent for that address.

### Storage verification state table

| State | Write boundary and rule | Recovery action |
| --- | --- | --- |
| Fixtures prepared | Generate a fresh fixture record for each expected address. Serve a record only after thaw and before the fixed deadline. Track each complete response by address. | An incomplete response earns no credit. A missing address fails storage verification. |
| Final freeze confirmed | Require matching container, cgroup and process identity, valid final counters, and a complete set of served fixtures. Resolve only the fixed storage paths under the frozen process root. | Skip extraction on failure. Keep the candidate frozen through removal. |
| Storage copied | Copy the database, WAL and disposable key into a private host temporary directory. Open fixed names without following symlinks. Require regular files, size limits, full reads and time remaining. Copy no SQLite shared-memory file. | Delete partial copies on any failure. The service's private temporary area bounds the lifetime of files after interruption. |
| Verifier started | Drop to the host's unprivileged account before parsing any candidate data. Run only installed verifier code with a clean environment and a fixed deadline. | Launch failure, timeout or a nonzero exit fails verification. Delete the extracted files. |
| SQLite state read | Open the copied database read-only and let SQLite replay committed WAL frames. Require a readable WAL and an intact database with the expected tables. | Corrupt, missing or unreadable storage fails verification. |
| Device evidence checked | Require the exact set of devices and one live poll snapshot per device. Decrypt each snapshot with the disposable key and compare it with the fixture served for that address. | A missing, extra, duplicate, undecryptable or mismatched record fails the run. |
| Verifier finished | Remove the private directory, including any SQLite scratch files. Remove the exact candidate while frozen and confirm removal. | A cleanup failure blocks the pass. Retain the container recovery record until removal is confirmed. |
| Controller verdict | Require successful preflight, interval and storage evidence for both sizes before continuing to the dev-service and diagnostics checks. Log the storage verdict in the service journal. Publish the existing diagnostics payload only after service recovery. | A failed check produces no result for this request. Candidate stdout cannot supply storage evidence. |
| Result pending recovery | Save the result with the run identity and a storage verification marker. After service recovery, require the marker before publishing the existing diagnostics payload. | Retire pending results from earlier controller versions that lack the marker. |

[#985](https://github.com/sixtyops/manager/issues/985) ·
[#986](https://github.com/sixtyops/manager/issues/986) ·
[#987](https://github.com/sixtyops/manager/issues/987)

## Slice 1. Trusted API client and fixed manifest

**Key points**

Install a root-owned client and fixed case manifest. Run them as an unprivileged
account outside the candidate checkout and pytest ancestry. Do not import
candidate modules or repository `conftest.py` files.

**Detail**

| State | Write boundary and rule | Fail-closed rule |
| --- | --- | --- |
| Not started | Read only the trusted manifest and client configuration. | Reject an unknown or missing required case before network access. |
| Request active | Write only to a private client scratch directory. Verify TLS and stop reading each response at the configured byte limit, before parsing. | Reject timeout, TLS error, malformed response, or response overflow. |
| Cases complete | Accept only fixed case IDs and trusted local assertions. Ignore candidate counts and verdicts. | Any skipped or missing case fails the run. |
| Result emitted | Write one bounded result record to the controller result pipe. | Reject malformed, oversized, duplicate, or forged result fields. |

## Slice 2 for [#960](https://github.com/sixtyops/manager/issues/960). Candidate network and API route

**Key points**

Use a dedicated Docker bridge for the API candidate when the operator enables
the route. Keep the memory probes offline. Keep the API route disabled until
all six slices are installed and the operator approves hardware execution.

**Detail**

The host installs two nftables tables. The inet table allows approved IPv4
TCP device endpoints and their replies. The bridge table drops all IPv6
egress, including link-local traffic to the host or other containers. The host accepts
only replies to its own connections to the candidate API. Docker DNS uses a
resolver address in the candidate's loopback namespace. The proxy listens on
host loopback and checks the container ID, run label, image, network ID and
upstream address before connecting. The trusted client verifies the server
certificate and hostname. The host holds the private key.

| Recovery state | Write boundary and rule | Recovery action |
| --- | --- | --- |
| Names reserved, network create not issued | Check Docker and both firewall tables for collisions before recording create intent. Stop on any collision or lookup failure. | Leave pre-existing resources in place. |
| Network intent | Save the bridge and network name and the IPv6 bridge table identity (`ipv6_table`) before creation. The inet table uses the network name. Save the full network ID after Docker returns it. | Require a matching run label and bridge before adopting a late create. If creation may still complete, keep the journal even if the name is absent. |
| Network ID saved, restrictions unconfirmed | Save the rules before the nftables transaction. Require both rule readbacks. Do not start the candidate until both match. | Locate the network by full ID and run label. Check both tables for a partial or late install. Retain the journal if the outcome remains uncertain. |
| Rules installed | Load both tables in one transaction. Read back both tables before candidate start. | Keep both tables until Docker confirms candidate removal. A missing table, read error, or mismatch blocks start. |
| Candidate intent | Save create intent before calling Docker. Save the full returned ID before start. | Confirm identity before adopting a late create. An absent name alone does not settle an interrupted create. |
| Container ID saved, start unconfirmed | Save the full container ID before Docker start. Require the image, run label, network ID and firewall rules to match. | Use the saved ID and reserved name for cleanup even if Docker start did not return. |
| Candidate started and proxy active | Check the container attachment and network membership before starting and before opening an upstream connection. TLS failure blocks the run. | The proxy closes with the controller. Recover the candidate by exact identity. |
| Device admission pending | After account and API verification, record lab recovery intent and the new IPv4 rules before one atomic table replacement. Require both firewall readbacks before enrollment. | Remove the candidate before removing either firewall table. Keep the lab recovery block if a final baseline verification is missing. |
| Candidate removal confirmed | Confirm the name and full ID are absent and persist that result before releasing the rules. | Remove the verified network and both tables. Keep the journal and block requests until all cleanup checks pass. |
| Proxy closed, network cleanup pending | Verify the candidate name and ID are absent before removing the verified network or either firewall table. | Check the network name and ID and both table names again before clearing the recovery record. |

## Slice 3 for [#960](https://github.com/sixtyops/manager/issues/960). Accounts and staged inputs

**Key points**

Provision accounts and firmware over the verified proxy. Keep device traffic
blocked during this slice. Start with an empty disposable inventory.

**Detail**

| Recovery state | Write boundary and rule | Recovery action |
| --- | --- | --- |
| Bootstrap credentials ready | Generate fresh passwords for the candidate and operator. Pass the credentials through a private subprocess input or environment. Keep them out of controller state and results. | Remove the candidate and its disposable volumes. Generate new passwords on a new run. |
| Bootstrap session verified | Require a same-origin login redirect, a session cookie and the expected username and admin role. Check that the AP, CPE and switch inventories are empty. | Stop provisioning on a mismatch. Discard the session with the candidate. |
| Operator session verified | Create the operator as admin. Verify the operator independently in a fresh session before staging firmware or setting lab defaults. | Stop provisioning if login or role verification fails. Discard both sessions with the candidate. |
| Firmware and lab defaults staged | Verify each approved artifact digest before upload. Compare the candidate firmware inventory with the staged files. Submit only the dedicated lab defaults as admin. | Keep device traffic blocked on any failure. Remove the candidate and disposable volumes before clearing recovery. |

### Candidate route recovery checks

**Key points**

Keep default-deny rules in place until the controller confirms candidate removal.
The journal identifies each resource before the next write.

**Detail**

| Recovery state | Write boundary and rule | Recovery action |
| --- | --- | --- |
| Network creation not confirmed | Record network intent before Docker create. Verify network identity and check for overlap before writing rules. | Keep the record if Docker cannot confirm the outcome. |
| Firewall written, readback incomplete | Record the intended rules before the nftables transaction. Read back the inet and bridge tables. | Recover the matching network and tables. Preserve the journal if firewall installation remains unconfirmed. |
| Attachment or upstream unverified | Check image, run label, network ID, address and exclusive membership before opening the upstream connection. | Refuse the connection. Close the proxy and recover by saved container identity. |
| Provisioning complete, firmware admission closed | Keep device egress blocked in this slice. Require approved lab inventory and an operator-approved hardware flag before a later slice opens firmware admission. | Recover the candidate and firewall by saved identity. |
| Network or firewall removal incomplete | Remove the network and rules only after container removal is confirmed. | Repeat identity and absence checks. Keep new requests blocked until cleanup succeeds. |

## Slice 4 for [#960](https://github.com/sixtyops/manager/issues/960). Device observation

**Key points**

Read the approved AP and CPE directly from the controller. Pin each device TLS
certificate and verify its serial and model. Use read-only accounts from a
separate host file. Candidate status cannot satisfy any observation check.

**Detail**

| Recovery state | Write boundary and rule | Recovery action |
| --- | --- | --- |
| Observer ready | Require two approved endpoints, distinct identities and separate credentials. Check the certificate before sending credentials. | Fail before device access if the manifest or credentials fail validation. |
| Baseline recorded | Send only a login and fixed status and boot bank reads. Save both validated observations in the controller journal before candidate start. | Discard in-memory tokens after each read. An incomplete baseline blocks the request. |
| Post-operation observation | Read the approved device after the controller's operation boundary. Require fresh reads, the same identity and consistent firmware. Save validated observations in the same journal. | Missing, stale, unexpected or unreachable evidence fails the request. A failed read does not advance the observation. |

## Slice 5 for [#960](https://github.com/sixtyops/manager/issues/960). Lab firmware update and restore

**Key points**

Update and restore the approved CPE before starting the AP. Use the verified
candidate route and one bank per operation. Require an independent firmware
transition and verify the original active firmware and bank after restore.

**Detail**

The runner requires an explicit operator-approved hardware flag. The controller
passes this flag after it consumes approval for the exact request and checks
the prepared candidate route.

| Recovery state | Write boundary and rule | Recovery action |
| --- | --- | --- |
| Route ready | Require the saved network and firewall identities, verified TLS proxy, staged firmware and approved device inventory before calling the runner. | Apply the slice 2 recovery checks. Keep the firewall until the candidate is absent. |
| Baseline verified | Compare a fresh independent read with the approved baseline before each device update. | Stop before sending a write if identity, firmware or bank differs. |
| Update intent saved | Record the role, address, baseline and approved image before the single-device API submission. | If the writer cannot be confirmed stopped, block lab recovery. Do not submit another write. |
| Update settled | Require terminal job evidence before recovery. Compare fresh independent observations with the approved target. | Stop new updates on failure. Restore a changed device only after the writer settles. |
| Restore intent saved | Save the approved baseline image and observed pre-restore state before the restore submission. | Any unverified restore blocks the lab. Do not retry an uncertain submission. |
| Baseline restored | Require a fresh observation of the original active firmware and bank. Save verification before starting the next device. | Allow controller cleanup after success. A failed update still ends the run. |
| Lab recovery blocked | Restore the dev service and remove disposable resources. Retain the controller journal if device recovery remains unverified. | Refuse new requests. The operator must verify lab recovery before retiring the journal. |

## Slice 6 for [#960](https://github.com/sixtyops/manager/issues/960). Acceptance and publication

**Key points**

Keep the diagnostic result schema for the existing workflow. Write a separate
versioned acceptance record for the release check. Bind it to the request and
installed suite and lab configuration. Approve one exact request at a time
through the root-owned lab plan.

**Detail**

| Recovery state | Write boundary and rule | Recovery action |
| --- | --- | --- |
| Network restricted | Read back the IPv4 and IPv6 rules. Verify attachment and TLS before provisioning. | On interruption, keep rules until the candidate is absent. Remove the network and rules by their recorded identities. |
| Accounts pending or verified | Record intent before provisioning. Require the verified operator session, staged inputs and every fixed API case before opening device access. | Remove the candidate and disposable volumes. Discard the sessions. |
| Lab access pending or active | Record the recovery block before the atomic firewall update. Require readback of the approved lab rules. | Remove the candidate before removing rules. Keep the lab block even after host recovery if final lab verification did not finish. |
| Inventory pending or verified | Record intent before adding the approved AP. Confirm that the table contains only that AP, its approved CPE and no switches before beginning firmware operations. | A mismatch or interruption leaves the lab recovery block in place. |
| Lab access closed and baseline verified | Confirm candidate removal, then independently read both devices again. Require the original active firmware and bank and both successful update and restore observations. | An interruption before verification leaves the lab block in place. Never repeat firmware writes during recovery. |
| Acceptance pending | Save bounded request-bound evidence after both storage checks. Require all fixed cases and independent observations. | Missing, stale or invalid evidence earns no acceptance record. |
| Recovery verified | Confirm the dev service, candidate route, probe and volume cleanup. Seal the pending record before removing the journal. | Publish only a sealed acceptance record. Retry publication after interruption while the evidence is fresh. |
