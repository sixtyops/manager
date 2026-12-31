# Changelog

All notable changes to this project are documented in this file.

## 1.4.1-dev7 - 2026-11-06

### Highlights
- The serial firmware queue replaces waves. New firmware uses 30-minute, then 120-minute, then full maintenance windows.
- Scheduled firmware updates use one bank by default.
- After an AP update, Manager reboots reachable CPEs that were connected before the update.
- Manager confirms CPE serial numbers and can rediscover a moved CPE.
- Operators can edit AP and switch logins from their device rows.
- Owners can validate, sign, and publish a dev release with one command.

### Known risks
- TNA-305 is not supported yet ([#745](https://github.com/sixtyops/manager/issues/745)).
- Scheduled rollouts have been proven on one lab AP only, not on a production site.
- v1.4.1-dev6 was tagged but never published.

### Added
- Admins can export an encrypted bridge archive from `POST /api/backup/bridge`. The archive keeps devices, users, settings, history, and the encryption key for the move to the new schema.
- The rollout database records eligible stragglers in the pending final wave in one transaction.
- The wave engine forwards straggler candidates with its batch and settings to that reservation.
- The scheduler selects only enabled, in-scope devices that still need a saved rollout target.
- Store device identity claims and MAC aliases with conflict holds.
- Require AP updates to confirm recovery for every CPE that was connected before the reboot.
- Pause CPE polling during traffic samples and hold the next write when evidence is missing.
- Scheduled firmware jobs can process exact CPE, AP, and switch entries in order.
- Manager records each device result before it advances to the next entry.
- After an AP update recovers, Manager reboots reachable CPEs that were connected before the update.
- Unreachable CPEs are skipped and logged.
- Add an Edit login action to AP and switch rows. Manager saves the new login, polls the device, and shows both results.
- Record each saved device login in the audit log, and report a failed switch poll as an error.
- Add an owner-run command to validate, sign, and publish a development release tag.
- The command waits for the Release workflow and reports the published artifacts.

### Fixed
- Run the read-only integration lane before publishing a release.
- Check the development Manager version against the release tag.

### Changed
- Manager copies legacy CPEs into device rows.
- It stores current link metrics in a separate table.
- Rollout records can save their member devices when created.
- Scheduled rollouts stay held until every saved firmware family clears its hold.
- Document the shipped serial firmware queue and current proof status.
- Update rollout, recovery, and lead handoff guidance to match current behavior.
- Use issue-linked changelog fragments for user-facing changes. Collect them into the versioned changelog at release time.
- Match the session proof to the checked-out CPE login-age policy. Require token invalidation, login recovery, and reuse with or without an age cap.
- Stop the proof when its session policy markers are missing, unknown, or conflicting.
- Allow the lead to change firmware on dedicated test lab devices for tests and validation.
- Require device read-backs after each write and record each change in the lead artifacts.
- The firmware integration test accepts an approved address bench plan name for held writes.
- Set `SIXTYOPS_TEST_ADDRESS_BENCH_PLAN` to pass the name on upgrade and restore requests.
- Firmware updates now use one bank by default. Both-bank updates remain available in Update Mode.
- One-bank jobs update CPEs before their parent APs.
- Show remaining devices, the current device, the pause reason, cutoff, and next window for scheduled firmware queues.
- Retry a resolved failed device first in a later window.
- Manager checks the Tachyon serial before each firmware write and can recover a moved CPE from recent AP peer reports.
- Firmware updates no longer need an address qualification entry or a lab plan.
- Document standing approval for firmware validation on dedicated lab devices and the dev host.
- Name the covered firmware test and dev host procedure.

### Fixed
- Config rollback now shares the device lock with config push. It verifies the applied config hash and reports an error when the read-back does not match.
- The final-wave scheduler skips stragglers whose last firmware update is inside the configured cooldown.
- Firmware updates now require verified reboot recovery and clean smoke proof.
- Require recovery counters to reach the saved pre-write values after a reset.
- Compare recovered link rates with every rate reported before the write.
- Added Tachyon users now use `username`, an MD5-crypt `password`, `level`, `enabled`, and `first_login=false`.
- Existing device user records stay unchanged.
- Keep template user validation errors free of account names.
- Report failed AP boot bank reads and retain the last good bank values.
- Delay repeated CPE login attempts after authentication failures.
- Clear the delay when credentials change or a login succeeds.
- Reject AP and switch updates without recognized form fields with a clear error.
- Manual AP polls clear backoff and report failed reads as errors.
- AP polls retain saved boot bank values after radio updates.
- Startup replaces the AP bank sync trigger in existing databases.
- The firmware fetcher now requires a published MD5 or SHA-256 before it registers an image.
- The firmware status API marks images without a recorded hash as unverified.
- The firmware fetcher now discovers Tachyon family pages from its firmware index.
- It reports unsupported families and page parse failures instead of silent success.
- Read firmware, active bank, and both bank versions after an ambiguous update result.
- Report success only after target firmware and recovery checks pass after reboot.
- Skip the live firmware test when no compatible newer or original image is available.
- Report sanitized job evidence and allow up to three minutes for restored bank state to return.
- Config polls stop when device credentials change during a poll.
- Later polls use the current credentials.
- Read the management IP mode from the Tachyon configuration during management reads.
- Hold address-change qualification when status and configuration disagree.
- Address-change proof now uses the full firmware version reported by the device.
- Named lab plans with `source_sha256` are rejected with a clear hold error.
- Verify recovery for the prior failed device first in the next maintenance window, without reflashing when it already reports the target firmware.
- Stop the queue again when recovery verification or smoke checks fail.
- Stop recovery when an open identity conflict matches the expected serial or radio MAC.
- After a crash, check the saved device location and serial with read-only requests.
- Return `already_current` for a device on the requested firmware during a stopped window.
- Keep the window stop for requests that would write firmware.
- Fail AP recovery when the CPE eth0 read is unavailable or invalid.
- Accept a missing eth0 link field only from a valid response.
- Firmware verification checks the full version and build reported by Tachyon devices.
- Manager saves and verifies the configuration snapshot before a pre-update reboot or firmware upload.
- CPE migration maps newer legacy observations to the existing migrated device, resolves duplicate legacy rows without blocking startup, and keeps AP or switch IP conflicts.
- The scheduler ignores legacy wave rollouts during queue admission. It keeps those rows as history and hides them from current scheduler status.
- Skip firmware families that Manager does not support.
- Use Tachyon's public TNA-303L page to find its stable firmware and checksum.
- Show the role and update stage of the current queue device as text in the status bar.
- Use "Firmware Hold" in hover text, and show the queue pause reason once, on its own row.
- Re-adding a switch clears its cached client and poll backoff.
- The next poll uses the saved credentials.
- Keep CPE sessions when a switch login changes.
- Reset the edited switch client and poll state only.

### Changed
- Operators can set the firmware window ramp in settings, and scheduler status shows the persisted cutoff and ramp window ordinal.

### Removed
- Removed SFTP backups; back up `./data` and `./firmware` with the encryption key.
- SixtyOps no longer sends anonymous firmware update telemetry. Existing setting values remain readable.
- Manager now uses browser session cookies as its only user authentication path. API token routes and storage support are removed.
- Remove the phased config-push dialog and controls.
- Keep manual device pushes and per-device previews.
- Remove the unused address qualification matrix and lab plan inputs.
- Firmware updates use the serial-confirmed recovery checks already in place.

## 1.4.1-dev8 - 2026-11-19

### Added
- Polling records a Tachyon device's authenticated serial as its stable identity.
- Competing serial claims create an identity conflict and do not promote the claim.
- Write a memory report when Manager receives `SIGUSR2`.
- Store the report in the data directory with mode `0600`.

### Changed
- The read-only bench wrapper accepts separate Manager and AP access files.
- It keeps the legacy single-file input and validates each source before use.

### Fixed
- The dev release script can trust successful CI on the nearest earlier commit when the main head changes only ignored paths.
- The script keeps git output from opening a pager.
- Cut long release notes at a line boundary and link to the full release page.
- Settings > Updates shows the host steps directly when this install cannot apply updates from the app, and it no longer shows an Update Now button there. Each step lists one command per line with a Copy button. Image installs get separate Docker Compose and docker run options and a link to the deployment guide on GitHub.
- The release notes box always shows its first line, and a "Show all release notes" button appears when more text follows.
- Update CPEs on the existing (ap_ip, ip) key; fill missing MACs and retain known MACs during incomplete polls.
- Hold all observations for an IP when one poll reports conflicting MACs. Preserve held CPE data while other peers continue. Run migrations only during explicit initialization.
- Manager records AP management settings before firmware updates.
- The queue stops if those settings change or the AP does not return on its management address.
- Keep active firmware job recovery data aligned when an AP address changes.
- Update the saved recovery locator and device list with the new address.
- Reboot Tachyon devices through the web UI endpoint. Use a reachability drop or uptime reset to confirm reboots, including firmware install reboots.
- Find the device after a reboot changes its address. Keep recovery within the original reboot deadline.
- Allow DHCP management addresses to change after firmware updates on the same VLAN when the expected serial is authenticated at the new address.
- Stop the update when management VLAN, IP mode, or address data is unavailable.
- Add a read-only bench mode to check a stopped firmware window against its AP.
- The mode prints fixed status fields and does not resolve the stop.
- Save AP recovery identity and selected CPE credential sources before an update.
- Persist the AP reboot deadline immediately before reboot or firmware install.
- Allow firmware window stop resolution outside window hours on a later local day.
- Keep the stopped window closed, including its overnight tail.
- Re-find an AP after its DHCP address changes during an update. Verify its identity and recovery checks before continuing the queue.
- Wait for the AP to report its management VLAN and IP mode before accepting its address.
- After a restart during AP recovery, Manager can record the verified AP address within the saved recovery limits.
- The interrupted job stays failed and requires operator action. Startup does not move inventory or write to a device.
- Use the scheduler timezone for firmware maintenance window identity.
- Hold automatic window identity until the timezone is resolved.
- Use unified CPE bank data to confirm an exact firmware build before skipping a manual update.
- Start the update when only cached CPE firmware data is available.
- The AP locator now accepts multiple verified addresses for one AP.
- It still stops when any candidate has a conflicting identity.
- Use the scheduler timezone for manual-day firmware stops and their resolution.
- Block manual firmware writes when the timezone is unavailable.
- Manual single CPE updates use the CPE role and recovery path.
- Single AP updates still require saved AP recovery intent.
- Require AP and switch roles before the device portal uses stored credentials.
- Reject CPE rows returned by AP lookups and use CPE parent credentials instead.
- Explicit device updates now confirm live firmware banks before reporting already current.
- Stale stored banks no longer prevent the requested update from starting.

### Security
- Pin bundled nginx to 1.31.9 to fix CVE-2026-123007 and four related CVEs.

## 1.4.1-dev9 - 2026-11-20

### Added
- Add a read-only API preview for the next scheduled firmware window.
- Show ordered devices, target firmware, ramp timing, and shared scheduler admission holds.
- Add one hashed service token for read-only inventory sync.
- Allow the token only on AP, CPE, and topology GET routes.

### Changed
- Rollout, settings, and interface documentation now match the shipped serial update flow.
- Scheduled updates run again when Auto-Update is on. The separate safety-readiness switch is removed.
- The update drawer explains that each device reboots before its firmware update.
- Manager ignores the old Pre-update Reboot setting.
- Ask for Save or Discard before closing the Updates drawer with unsaved changes. Show the full pause reason and recovery step for each paused update state.
- Use distinct fills, icons, and labels for status and selected controls.
- Keep status text at or above 4.5:1 contrast, including settings and history.
- Keep device values on one line in the device table.
- Scroll the table horizontally when the window is too narrow.
- Show the deferral reason and next scheduled window when a firmware queue defers devices.
- Keep the report visible after a restart until the next enabled window starts.

### Fixed
- Keep the API responsive during startup polling by removing repeated log-redaction regex compilation.
- Settings saves now keep fields that the operator did not change.
- Failed saves show the API error and do not report success.
- Show when weather data is unavailable and when a temperature was sampled.
- Remove the unused Parallel setting and clarify manual and scheduled bank modes.
- Scheduled firmware jobs record why each device was deferred when the queue stops.
- Job history keeps the reason after reload.
- Keep checking the schedule after a deferral. If a job defers every device, wait until the next eligible window or a target change before retrying that target.

## 1.4.1-dev10 - 2026-11-23

### Changed
- Document scheduled firmware cutoff, deferral reports, and queue preview behavior.

### Fixed
- Reduce memory use during config polls. Manager keeps encrypted snapshots and checks for missing snapshots without loading full configs.

## 1.5.0-dev1 - 2026-12-08

### Highlights
- Remove RADIUS, LDAP, device groups, and dead routes from the firmware core.
- Fix scheduled maintenance window closure.
- Unknown-model CPEs no longer hold the whole queue ([#977](https://github.com/sixtyops/manager/issues/977)).
- Never label beta firmware as stable ([#1041](https://github.com/sixtyops/manager/issues/1041)).
- Improve bench validation and release evidence.

### Added
- The bench controller uses fresh run credentials and stages approved firmware by SHA-256 digest.
- The bench controller can record firmware and boot bank evidence directly from approved lab devices with separate read-only accounts.
- The dev bench publishes release evidence after it verifies both lab devices, storage, cleanup and dev service recovery.
- Use `sixtyops-bench-submit` to queue attested Manager images for isolated bench runs.
- The controller limits storage and restores the original dev container after each run.

### Changed
- The Manager status marks use the earlier look again.
- The site hero uses its earlier status marks, legend, counts, and colours.
- The troubleshooting index now links to separate symptom guides. Scheduled firmware queue references now match the current API and queue behavior.
- Show each scheduled device's next window as an estimate.
- Show a known blocker or state that admission status is unavailable.

### Fixed
- Make every control at least 44 pt and all field text 16 px on phones. Desktop density is unchanged.
- Firmware chips, status bar buttons, the selected day, user menu items and the ssl-setup back link reach 44 pt and 16 px on phones. Desktop is unchanged.
- Website: nav, footer, hero, and contact links now have a 44 pt hit area. The install commands wrap on phones, are keyboard reachable, and have a Copy button.
- Manager stores durable closure records for firmware windows.
- Manager keeps a maintenance window closed after its cutoff or a device failure.
- Manager reads Tachyon summary labels when the page changes its HTML format.
- Manager selects the highest release that is not marked beta when labels are missing.
- Reject stored RADIUS templates before a manual push starts.
- Skip stored RADIUS templates during automatic enforcement.
- Keep header controls inside narrow screens when the clock and role badge use long values.
- Keep site and device names readable on phone screens.
- Keep the full name available on keyboard focus.
- Expose aggregate health dots as named images for screen readers.
- Keep the health description available on hover.
- Show the scheduler's effective Firmware Hold state on firmware files.
- Keep missing scheduler state held and unavailable.
- Firmware Hold help now explains which date starts the hold.
- It also explains how legacy files are handled.
- Keep scheduled windows that end at midnight in the next-window estimate.
- Preserve the schedule timezone when checking overnight windows.
- Show why the next maintenance window is unavailable.
- Show an unavailable label when no reason is available.
- Add midnight as an end time for maintenance windows.
- Keep a saved midnight end time when the operator saves settings.
- Show enabled configuration policies as enabled.
- Do not imply that enabling a policy applies it to a device.
- Compliance checks report unknown when a device poll fails or config evidence is older than 25 hours.
- The device table labels unknown compliance and separates it from drift.
- Limit compliance checks from the selection toolbar to selected devices.
- Return only the selected devices in the compliance result.
- Limit selected IP values in config compliance requests to 1000.
- Return HTTP 400 when a request has more than 1000 IP values.
- Refresh the Last Checked value after a compliance check.
- Failed polls keep the last successful time and show Poll failed.
- Include history completed during the final second of the selected end date.
- Filter job history by status and date. Load more than the first 100 matching jobs.
- Show cancelled device counts in the By Job history table.
- Manual updates stop when a device family has no selected firmware.
- The Updates message names where to select the firmware.
- Automatic config polling uses Manager's resolved timezone.
- The schedule controls show the resolved timezone.
- Show devices with unknown firmware as unknown. Do not count them as update work.
- Use neutral text for chart labels and match CPE table marks to chart state shapes.
- Show all CPEs after selecting a chart point.
- Press Escape or select the same point again to clear the selection.
- The Config tab explains how a config push applies enabled policies.
- The help text describes policies matching settings on the device.
- Run offline memory probes against the verified image digest. Bound probe output and recover leftover probe containers.
- Scheduled firmware admission now holds when weather data is missing, stale, or invalid.
- The scheduler retries weather checks and reports failure only after an attempt fails.
- Scheduled firmware jobs recheck Weather Guard before each device.
- Unverified weather defers remaining devices to the next window.
- Weather Guard reports location unavailable when a configured ZIP code does not resolve.
- Skip devices with unknown models during scheduled firmware updates.
- Keep shared management addresses blocked from the update queue.
- Keep the OpenTelemetry API version compatible with FastAPI's logger setup.

### Removed
- Remove the unused analytics, uptime, jobs report, and quick-add API routes.
- Keep the protected device history CSV export for the history download button.
- Manager no longer loads feature or license gates. Existing route roles stay in place.
- The feature and license API routes are removed.
- Removed the RADIUS rollout and device push routes.
- Removed the RADIUS rollout helpers and UI controls.
- Remove the in-process RADIUS server, local users, and LDAP support.
- Remove the RADIUS API routes and the `pyrad` dependency.
- Remove the RADIUS configuration policy form.
- Reject RADIUS config-template categories in create and update requests.
- Remove the retired RADIUS server port, setup guides, and website claims.
- Remove the retired RADIUS hardware test input.
- The device group API routes are removed.
- Existing device group rows remain in the database.
- Remove the unused Smoke strict mode setting from settings and the database defaults.
- Smoke test failures continue to stop the rollout.
- Manager no longer creates or keeps the retired RADIUS server tables.
- Manager no longer adds retired RADIUS server settings by default.
- Startup removes stored settings for the retired RADIUS server.
- Retire the disabled dev hardware and SSO workflows. Release benches will use the `dev-bench` workflow under construction in [#944](https://github.com/sixtyops/manager/issues/944).

## 2.0.0 - 2026-12-30

### Added
- Manager can stage a unique per-device admin password with a durable rotation record. The device keeps its verified password until Manager proves the new one. No device writes run yet.
- Polls, backups and restores skip a device while its password rotation is open. The device list API reports the open rotation, and recovery status reports rotations since the last backup.
- Manager lists public Cambium ePMP releases and caches the latest stable image for each of ten product variants.
- Set a minimum interval between firmware updates for each family. Mark a pinned security update to bypass that interval.
- Admins can snooze scheduled firmware updates for a site or device for 7, 14, or 30 days. An AP snooze includes its CPEs. Resume updates early in Fleet.
- Pin a discovered firmware release that is not downloaded yet. Manager downloads it and checks the digest before a rollout can use it. The target shows Downloading or Verify failed, with a retry of the same version.
- Add an optional OpenBao Transit password source for password rotation staging. Manager keeps the encrypted device credentials available during an outage.
- Standards accept `timezone`, `dns`, `client_isolation`, and `https_only`. Fleet compliance reads Tachyon timezone and DNS, ePMP DNS, and Wave DNS and client isolation from backups. Other vendor fields show Unknown.
- Manager now supports firmware rollouts for Tachyon TNA-303L-65 radios.
- Add an opt-in Manager dev hardware acceptance stage with offline checks for device scope, write validation, and recovery.
- Fail the bench run if redaction or log writing fails.
- Add the Rust Manager binary with SQLite startup checks and a live health endpoint.
- On shutdown, Manager allows up to five seconds for active HTTP requests to finish.
- Set up the first admin and sign in to Rust Manager with an admin, operator, or viewer account.
- For remote access, use a TLS reverse proxy on the Manager host.
- Signed-in users can read saved settings. Only administrators can change them.
- The Rust queue checks each scheduled claim against its maintenance window. It accounts for daylight saving time and defers new starts at the cutoff.
- Add the Rust recovery store and encrypted SQLite export. The store accepts secrets after recovery key verification.
- Manager keeps its recovery key in a private directory outside the database directory.
- Rotate the Rust data key while Manager serves secret reads. The saved recovery key opens backups from before and after rotation.
- Upload and validate encrypted Manager backups with the saved recovery key. Validation leaves the live store unchanged.
- Manager 2.0 can activate a validated backup with its saved recovery key.
- Restore signs out all users and clears device observations.
- Add site and device inventory APIs to the Rust server. Keep device credentials in the encrypted secret store.
- Show site topology and device status through the API and send bounded updates over an authenticated WebSocket.
- Set configuration standards by scope and see which assignment supplies each device field.
- Assign standards to AP groups and inherit them on member APs and their CPEs.
- Register Tachyon APs through the Rust API and list their polled status.
- Approve each AP certificate pin through the public pin approval route.
- Administrators can read paged audit events in the Rust API. The audit log reports rejected sign-ins as refused.
- Manager 2.0 saves configuration intent and global Stop across restarts.
- Manager records the start and result of each permitted configuration write.
- A failed configuration attempt closes its window. An admin must resolve the hold before work can start in a later window.
- The WebSocket sends the latest active configuration job on connect and after a new job is accepted.
- Signed-in users can list and read stored Tachyon config snapshots through the Rust API.
- Admins and operators can save a scrubbed config snapshot from a verified Tachyon device through the Rust API.
- Compare scrubbed versions and back up verified Tachyon devices daily. Keep the newest 50 versions and preserve linked snapshots.
- Add the Cambium ePMP reader for Manager 2.0.0. Local tests cover identity and native configuration export.
- Wave debug logs show the running firmware platform after a verified read. Unknown builds report `unknown`.
- Rust Manager can store checksum-verified firmware uploads and record administrator approval for an exact Tachyon model and version pair.
- After a restore, an administrator must approve each image again. Manager records the new approval in the audit log.
- Preview a configuration draft to see capability gaps, affected devices, and the maintenance window before approval.
- Require a valid preview proof to approve a configuration draft. Reject approval for changes with class Unknown.
- Use nine new read-only MCP tools to inspect topology, firmware, rollouts, maintenance windows, system status, backup history and audit events.
- Show configuration attempt status. Let submitters and administrators cancel configuration jobs.
- Verify Tachyon NTP changes through the configuration executor and link scrubbed snapshots to the write audit.
- Audit rows can store the actor type and result.
- Older audit rows keep unknown values as null.
- The config worker can admit one Safe plan per device, field, and standard revision.
- The worker stays off until a production executor is available.
- Add a scheduled NTP bench mode with private input files and redacted evidence.
- All bench modes accept the shared AP access file with NTP fields. The scheduled NTP bench requires complete evidence to pass.
- Add approved single-device Tachyon firmware staging and activation through the Rust API.
- Verify the running version after reboot and refuse attempts while global Stop is active.
- Added hardware security key registration and plan bound arming grants for fleet work.
- Added verified grant status and single use grant consumption.
- Add an admin API for serial Tachyon firmware rollouts.
- Each rollout freezes device order and requires a hardware YubiKey grant for its plan and window.
- Run approved Tachyon configuration jobs with hardware key arming, encrypted snapshots, and full readback.
- Apply NTP, remote syslog, and SNMP changes while preserving unrelated settings.
- Rust polling now discovers and verifies Cambium ePMP and Ubiquiti Wave devices.
- Their read drivers are mounted in production.
- Add an embedded Rust v2 operator dashboard for fleet, safety, compliance, hardware key arming, and audit workflows.
- Serve dashboard assets from the binary with a strict same-origin content security policy.
- The standards drift API reports read-only compliance across supported vendors.
- The v2 dashboard shows fleet compliance status and drift details.
- Add a radio with only IP address, username, and password. Manager discovers the rest from the radio and syncs the site from SNMP location.
- Show an SNMP location mismatch badge with a Hardware YubiKey-armed fix action when a radio reports a different location than its assigned site.
- Add a read-only MCP server (`sixtyops-manager mcp`) with fleet config-hinting prompts.
- The operator's AI agent can inspect sites, devices, scrubbed backups, standards, and drift, then draft standards and preview blast radius. Fleet writes still require the operator's physical Hardware YubiKey touch.
- Add the vendor/model registry as the single source of truth for supported devices, with the Tachyon write gate reading it instead of a duplicate list.
- Add the vendor-driver skill and the fast vendor conformance gate (`lint_vendors.py`, run by `lint_manager.py --all`) so registry, poll SQL, backup, and SNMP location handling cannot drift.
- Manager can discover the MikroTik hEX S over pinned SSH and verify an encrypted first-add snapshot in the bench build.
- The bench can test one manual ARM64 CHR update. Physical and scheduled RouterOS updates remain disabled.
- Manager now adds a CPE that a trusted AP reports. Manager pins the CPE certificate on first contact and tries the parent AP credentials.
- The CPE appears in Fleet under its AP. A later certificate change still fails closed.
- Manager now lists routers separately in site topology. Discovery checks the approved HTTPS endpoint before login and stops on a refused or changed certificate.
- Fleet now renders as a collapsible site hierarchy from `GET /api/topology` with WCAG color-and-shape status indicators, live status filter chips, and persistent `/ws` updates (broadcasts newly trusted radios, SNMP site moves, and auto-discovered CPEs in real time).
- Added an Edit Radio dialog (IP, site, role, parent AP, optional credentials), a two-snapshot colorized config diff picker, and a backup download link after creating an encrypted backup.
- The `/login` and `/setup` pages are now styled with the shared design tokens, and the viewer role sees a read-only console with write actions hidden.
- Log a structured `ap.peers_reconciled` summary for every AP peer reconciliation, with counts for onboarded, relocated, and each skip reason.
- Ignore all-zero placeholder MAC addresses when registering device radio MACs.
- Add a Settings tab with operations and rollout settings and admin-only human user management.
- Administrators can change a user's role or disable the account. Disabling a user signs out that user at once.
- The operator can drag and drop a firmware file in Step 1 and see its name and size before upload.
- The operator can list uploaded firmware artifacts, copy a full SHA-256, and use an artifact to prefill the approval and rollout steps without retyping the checksum.
- Log secret-free structural diagnostics when a Ubiquiti Wave read is rejected.
- Include only JSON key names, array shapes, and field types in the log.
- Never log device values, addresses, serials, or credentials.
- Manager now finds a missing AP's new address from its connected CPEs and moves the AP record to the verified address.
- Manager reads connected SMs from supported ePMP AP tables and reports rejected reads with the step, HTTP status and known field types. It keeps credentials and device identifiers out of these reports.
- Detect radios with HTTPS disabled during Add Radio probing and polling, and show a prominent HTTPS-off warning with an Open HTTP login link so the operator can enable HTTPS. Manager never sends credentials over HTTP.
- Add separate SSH host key and HTTPS certificate trust for read-only MikroTik CHR discovery.
- Manager now reads connected stations from a trusted Wave AP during the poll.
- Manager adds each valid station as a peer of the AP. A missing or failed stations reply does not block the AP poll.
- Manager stores a validated Wave MAC in interface MACs after a poll.
- Show reachable radios that Manager cannot manage yet as not manageable, not offline, with a dedicated Fleet filter and summary count.
- Scheduled firmware rollouts now dispatch automatically when their maintenance window opens, under the live YubiKey grant of the admin who armed the plan.
- The rollout form now defaults to the next maintenance window when the schedule is enabled, and shows the resolved window hours and latest start time.
- Administrators can approve an intentional firmware downgrade with the new allow-downgrade option.
- Downgrades stay blocked by default. Same-version installs stay blocked.
- Manager downloads verified Tachyon firmware. Administrators can pin a version and prepare a scheduled rollout for hardware arming.
- Fleet IP addresses open the radio in a new tab.
- CPE rows show a tree connector and AP rows show their CPE count.
- Use the Overview tiles to check site health, review activity and estimate when eligible devices will finish.
- Admins can preview the next wave on a time bar and save the first window limit before arming work.
- Dev bench mode (`MANAGER_ALLOW_DEV_BENCH_KEY`) lets administrators allow passkeys for arming in Settings (requiring proof from an existing arming key when one is registered); production instances require hardware keys.
- Manager now opens the SvelteKit console at /. Use Firmware to review targets, confirm downgrades and arm a rollout.
- The /next address redirects to the same console.
- Manager now reads Tachyon TNS-100 switches and lists them under their site as read-only devices.
- Add an opt-in software WebAuthn key and a scheduled firmware bench driver for the dedicated dev lab.
- Manager discovers Ubiquiti Wave stable, release candidate, and beta firmware for Wave APs and Wave Nano.
- Manager can now discover and cache firmware from a configured HTTP or HTTPS mirror. It verifies each file against the SHA-256 digest in manifest.json.
- Weather Guard blocks scheduled firmware updates when the temperature is below the configured limit or a current reading is unavailable. The weather status API shows the current reading and any hold reason.
- Tap the activity icon on Overview to check firmware progress, holds, and recent results.
- Drag the glass highlight to change tabs, trend views, compliance filters, or the rollout curve preview. Icons show how each curve groups radios by night.
- Dark mode uses black and charcoal surfaces. The console follows the system motion setting. Use the hour picker in Firmware → Options to set the maintenance window and check its duration.
- Show the requested concurrency ceiling and the effective serial limit in scheduled firmware previews.
- Set a Linear concurrency limit from 1 to 16 in Firmware options. The console shows the requested limit, the nightly cap of five and the engine's effective limit.
- Add one-step single-device (`/api/configs/{ip}/download`) and fleet ZIP (`/api/configs/export`) downloads for scrubbed, site-and-device-named configs, and surface backup history and default latest-two diffs in the operator console.
- Tachyon TNS-100 switches now get encrypted config backups and pre-update config exports. Manager reads the switch SNMP location for Site sync.
- Admins can retry a failed device poll. Manager limits retries to one per device every 15 seconds.
- The topology API shows AP-reported model, firmware, and system name hints for unverified CPEs.
- Hints disappear after direct verification and never authorize writes.
- Manager detects Tachyon TNA-305A, TNA-305X, and TNA-303L-65-LIB radios and polls, backs up, and reads the SNMP site for them.
- Manager downloads TNA-305 firmware. Config writes and firmware updates for these models stay blocked until lab proof.

### Changed
- Show each firmware version in the Updates drawer as one row with one status word, such as Waiting, Ready, Blocked or Beta. Tap the word to see why.
- The Updates drawer shows the version that Latest resolves to for each model. It skips files that Manager cannot verify.
- The row shows "After save" while an unsaved pin, Latest or beta change decides the version.
- Record the password derivation source and key version for each rotation. A failed derivation consumes its allocated version.
- Add firmware dispatch for Ubiquiti Wave and Cambium ePMP. Accept ePMP two-part versions such as 4.8 as zero-patch releases. Require bench proof before production admission.
- Use release approvals for new firmware builds. Allow approved Cambium uploads as rollout targets and explicit device selection for scheduled dev-bench tests. Save Wave pre-update snapshots from JSON and system.cfg exports. Accept Wave idle upgrade responses and log rejected status or uploads with sanitized diagnostics.
- Click outside any dialog to close it. Snooze updates is now a hover icon on site and device rows. Download fleet configs uses a download icon.
- Hide Firmware Targets families that have no radios and a default policy. Show one row per family with a Follow or Pinned select. Show short rollout start times and lowercase family names in Rollout History.
- Fleet filters open in a popover under Filters. Add Vendor, Role and Snoozed filters, a site menu with device counts, and removable active-filter chips. Remove the Fleet Refresh button.
- Require fresh readback before retrying an uncertain configuration write.
- Poll due devices fairly across sites. Reserve poll capacity for first contact and health checks.
- The Rust peer poll reads its expected AP model from `SIXTYOPS_BENCH_AP_MODEL`.
- Keep model values out of access files.
- Rebuilt sixtyops.net as a static site with no third-party requests. It adds a vendor support table that matches shipping capability flags, safety controls, an agent prompt and setup steps.
- Make the console calmer: one filled primary action per view, quiet text actions, and a segmented Fleet status filter. Move Back up config, Edit, Copy IP, Open radio UI and Remove into a "More actions" menu on each Fleet row.
- Manager identifies any Cambium ePMP radio by generation (ePMP AC or ePMP AX), not by a fixed SKU list. It discovers, polls, and backs up unlisted SKUs. Config writes stay off for Cambium. Firmware updates stay off for ePMP AX.
- The Firmware tab now shows the next automatic rollout first: the window, the cutoff, and the eligible radios by model, with the canary group first. One YubiKey touch creates, approves, and arms the plan.
- Set a target version per firmware family, or check for updates, from the same tab. Manual upload and manual approval move under "Advanced".
- Build and publish the Rust Manager v2.0.0 binary and container image.
- Run Manager in a non-root container with bounded CPU and memory.
- Reject primary UI forms that request device or firmware metadata Manager can discover.
- Check rendered checkbox alignment and flag North Star #5 UI regressions in review focus.
- Firmware Timing fills in the browser time zone for new schedules. Choose another zone from the list if needed.
- Use the scheduled updates switch to set the maintenance window. Each rollout still needs arming.
- Overview shows the maintenance window, config drift and a line graph of the fleet share on the desired firmware version. The console shows times with AM and PM.
- Offline counts stay neutral outside maintenance windows. Offline CPEs stay informational at all times.
- Choose a nightly firmware rollout curve and see when arming starts. Overview shows live progress and holds. Review pending radio pins directly in Fleet.
- Enable production firmware rollouts for Wave-AP-Micro and ePMP AC.
- A stepping-stone target upgrades older radios and skips newer radios unless the operator confirms a downgrade.
- Remove unused droplet, merged-shape and frosted-card effects from the liquid-glass shader.
- Firmware updates admit only models that the device registry marks as lab-proven: Tachyon TNA-301, TNA-303X and TNA-303L-65, Cambium ePMP AC and Ubiquiti Wave-AP-Micro.
- Manual firmware updates now block unproven Tachyon models (TNA-303L-65-LIB, TNA-305A, TNA-305X and TNS-100), as scheduled updates already do.
- Config permits, results, and no-effect releases now also require a registry model with proven config write support for the device role. TNA-303L-65-LIB, TNA-305A, and TNA-305X fail closed at permit time. Before this change, the Tachyon config read and standards admission already refused these models.
- Fleet shows radio hostnames first, with lighter type for IP addresses and versions, and links to each family's firmware target. Overview links to missing targets.
- Firmware groups versions by vendor, combines the schedule and safeguards, and shows compact rollout history.
- The console follows the system theme. Rollout history groups devices by firmware family and target version. Failed groups open first.
- Fleet mobile aligns the hostname/IP and model/version columns, and a tap on a device result in Firmware Progress shows the IP, the starting version, and the elapsed time.

### Fixed
- Cancelling a failed scheduled rollout keeps its maintenance window blocked. Planning can resume in a later window.
- Fix firmware uploads that fail when the multipart body arrives in large chunks.
- Fleet shows a green check when Wave and ePMP firmware matches its target. Hover over a device indicator to check its status.
- Audit verification reports Syslog forwarding as disabled when the configured address is invalid.
- Keep the dev hardware lock connected when the bench wrapper starts pytest on macOS.
- Bench write procedures stop when a previous run leaves an unresolved recovery record.
- Restore saved Tachyon certificate fingerprints as pending for administrator approval.
- Accept a verified poll in the same second as discovery. Reject results from claims made before restore.
- Rust backup restore keeps device config snapshots and their last successful capture time.
- Manager logs and audits overdue Tachyon config backups and repeated backup failures. If configured, Manager sends one Slack alert per incident.
- Keep health polls running at the minimum poller concurrency.
- Service token use, create, and revoke events now use the shared audit logger.
- The audit rows remain part of the service-token transaction.
- Manager tracks a Tachyon CPE after it moves to another AP.
- Manager defers moves when identity or destination ownership is unclear.
- Require signed WebAuthn registration proofs and hardware armed grants before configuration writes.
- Reconcile interrupted config writes after restart while Global Stop is active.
- Keep queued config writes blocked until the operator clears Stop.
- The approved config run waits briefly for a transient poll or backup site lease to clear.
- The load test reports the API error body when restart recovery fails.
- Background polls and backups now yield a site to an armed queued configuration job while Global Stop is inactive. Polling continues during Global Stop.
- The Add radio dialog now reads the radio certificate and lets the operator trust it inline before credentials are sent. The fleet list shows pending, discovering, and online states correctly and refreshes itself until discovery settles, and the first config backup runs automatically after discovery.
- Fixed Global Stop so the operator can resume operations from the UI.
- Fixed Config Compliance so the operator sends the canonical `ntp` and `syslog` keys, picks a target from a selector, saves a standard, and arms an approved job with a YubiKey.
- Fixed backed-up config viewing so the operator can open config history and diffs from Fleet.
- Fixed firmware rollouts so active rollouts persist across a browser refresh and the operator picks radios with checkboxes instead of typing IDs.
- Added a UI-to-API contract check so unmounted API calls and legacy standard keys fail the lint.
- Exclude routers from radio backup alerts and radio compliance drift evaluation.
- Fixed firmware rollouts breaking when a CPE roamed to a different AP mid-rollout.
- Wave selection and claiming now use the live site and live parent AP, so a roamed CPE defers until its new AP succeeds instead of colliding or holding the rollout.
- A CPE that roams while its update is in flight can now still record its result, and only its new parent AP may run ahead of it at its live site.
- Manager now reads the connected SM model name from Cambium ePMP AP status reports.
- Fixed the Wave reader to accept the namespaced `wave-mac:<MAC>` board identity from `identification.mac` when `serialNumber` is absent, as on real Wave-AP-Micro firmware.
- Fix the Wave export reader to accept real Wave-AP-Micro firmware without a `services` section.
- Read the role from enabled wireless interfaces only, so a disabled backup radio does not block the read.
- Extract the Site location from `system.location` when `services.snmpAgent.location` is not present.
- Manager now reads connected CPEs from Wave-AP-Micro statistics when the AP reports the MAC and management address under `common`.
- Fixed TLS pin capture and pinned reads for embedded devices that serve a self-signed `CA:TRUE` leaf certificate (such as Cambium ePMP), without weakening pin, validity, or key-strength checks.
- Normalize Tachyon firmware versions from device reads and approvals so `A.B.C rev D` and `A.B.C.D` match.
- Support TNA-302, TNA-303L and TNA-303L-65 models, and allow 300 seconds for firmware stage uploads.
- Resume on a held firmware rollout works again. The button now sends the resume key that the server requires.
- Firmware waves now update CPEs before APs after roaming and continue after a successful wave. Hardware grants distinguish firmware rollouts from config jobs with the same ID. Manager disables firmware support for unproven Cambium and Wave models and allows five minutes for firmware uploads.
- Manager resumes audit forwarding without replaying old alerts. Firmware updates reserve the site and hold interrupted rollouts for review after restart.
- Firmware rollout steps continue after a browser disconnect and retry site leases held by polls or backups.
- The cutoff stops new flashes and lets active flashes finish. Startup restores held flashes to readback recovery.
- Pin the Tachyon TNS-100 self-signed v1 RSA-1024 certificate so an admin can approve its TLS trust.
- Wait for reboot evidence after a Tachyon firmware update before checking its version.
- Resume site polling after a firmware attempt is held and record the observed and target versions when verification fails.
- Cancel a rollout to clear its held attempts and allow a new rollout for those devices.
- Verify and record a replacement Tachyon TLS pin during an armed firmware update.
- Verify TLS 1.2 SHA-2 RSA signatures on pinned legacy Tachyon certificates.
- Cancel a failed rollout to allow planning for the next scheduled window.
- Manager tracks Cambium ePMP CPEs by radio MAC when their IP addresses change.
- Linked CPEs follow AP site changes unless they have a separate site assignment.
- Weather Guard clears failed readings and releases rollout claims when weather blocks dispatch. Repeated unavailable readings send a syslog alert.
- Glass tabs keep a light highlight in dark mode and turn translucent when dragged. Buttons show a soft reflection as the pointer moves over them.
- Keep Global Stop available while the schedule hour picker is open.
- Retry after a concurrency preview error reloads the limits without submitting the settings form.
- Unassigned Cambium ePMP radios join the site in their SNMP `sysLocation` again after a config backup.
- Show a stable-to-RC firmware target, such as 4.1.3.1 to 4.1.3.2-RC1, as a downgrade in Fleet.
- Preserve each device’s firmware update cadence after restoring a backup.
- Fix MCP sign-in over HTTPS: accept the `__Host-session_id` cookie and name a bare `MANAGER_SESSION_COOKIE` by URL scheme.
- Login rate limits now bucket IPv6 clients by /64 and treat IPv4-mapped addresses as IPv4.
- After 30 failed logins for one username across all addresses in 15 minutes, Manager delays each login for that username by 1 to 2 seconds and logs `auth.account_brute_force`. The account never locks.
- Viewers can no longer read device config snapshots or diffs. Only operators and admins can read config content.
- Manager accepts the `dev-bench` username when `MANAGER_ALLOW_DEV_BENCH_KEY=true`. Manager still rejects it when the flag is off.
- Rollouts no longer admit Tachyon models without firmware proof. A persisted rollout skips them, so they cannot stop the queue at dispatch.
- Block scheduled firmware auto-follow when its feed is disabled. Explicit local pins remain available.
- Make standards drift vendor matching case-insensitive and derive CPE onboarding radio vendors from the device registry.
- Preserve validated Tachyon `/services/remote_syslog` fields in scrubbed config snapshots so syslog drift evaluation works against stored backups.
- After a restart, Manager records verified firmware updates and holds the rollout with a reason if an attempt failed, is missing, or lacks verification.
- Stop lab firmware updates when the remote hardware lock holder stops replying.

### Removed
- Remove the retired Python service and browser assets. Archive the dashboard renders and graph behavior.
- Removed the rogue DHCP incident module, API routes, UI panel, and database table because it made assumptions unsupported by target fleet hardware.

### Security
- Require hardware keys outside dev bench mode and bind config job grants to their job and maintenance window.
- Harden HTTPS sessions, login limits, and access to device credentials and configuration exports.
- Restrict automatic CPE onboarding to private and CGNAT addresses. Check the radio protocol before sending credentials during onboarding or post-update re-pin.
- Limit peer lists and device metadata. Escape control characters in audit syslog.
- Require a trusted hardware attestation root before registering an arming key.
- Verify packed X.509 attestation chains and leaf signatures during registration.
- Scheduled firmware rollouts now bind the server-resolved maintenance window (start and cutoff) into the rollout plan digest and YubiKey arming grants, with at most 24 hours of advance signing.
- Every firmware device write rechecks Global Stop, the scheduled window, and the bound admin grant before stage and activate; demoting or disabling an admin, revoking a key, or engaging Global Stop revokes all bound grants so resume requires fresh YubiKey arming.
- Require an existing YubiKey touch to add or revoke a key after setup. Block web revocation of the last active key.
- Use each admin's own keys for arming. Explain when a scheduled cutoff exceeds the 24-hour limit.
- Keep the HTTP listener running after transient accept errors and limit slow request bodies and connections per peer.

## Unreleased

### Added
- Serialize manual and scheduled firmware jobs under one process-wide owner.
  Refuse a second admission with a clear reason and keep ownership through
  job recovery and finalization.
- Parse Tachyon serial numbers, per-interface MAC addresses, and the
  management interface and VLAN from status responses. Normalize valid MACs
  and reject invalid identity claims. Add sanitized AP, CPE, peer-list, and
  switch captures as parser fixtures.

### Fixed
- Recheck address-change qualification at the pre-update reboot, every Tachyon
  firmware upload attempt, and the install trigger. Denied writes keep a visible
  deferred hold for the current window without recording a failed-window stop.
  Use source hash and management IP mode from each live read; hold when either
  field is missing instead of using stored inventory values.
- Require release validation against the candidate commit before signing a tag.
  The validator can read its development host and credentials from environment
  variables.
- Read the release validation password from the environment or a private file.
  Reject password command-line arguments to keep credentials out of process
  listings.
- Reserve each scheduled rollout wave with its window key, member assignments,
  and settings snapshot in one transaction. A failed job admission consumes
  that window, and pending members retry in a later window without advancing
  the phase. Log and job admission use the bank mode from that reserved
  settings snapshot.
- Validate Tachyon peer-list MAC claims before exposing them as CPE identity.
  Include switch management interface, VLAN, and MAC data in normal device info.
- Firmware updates now stop new device writes after the first failed snapshot,
  pre-reboot, flash, recovery, or smoke gate, or an unexpected device task
  error. The stop uses the maintenance window instance key and survives manager
  restart. Device work runs one complete recovery sequence at a time. An
  operator records the failure resolution in a later window before the engine
  admits more firmware writes. Manual stops outside configured windows use a
  local-day identity and can be resolved on a later day. Resolution compares
  parsed window start dates and rejects same, earlier, legacy, or malformed
  window identities. Existing rollouts
  with a date-only last-wave marker wait for a window whose start date is
  after the marker date. This also blocks ambiguous overnight markers.
  Scheduled reboots and flashes recheck current safety readiness and the window
  after device preparation. The write gate also rechecks the stop record,
  readiness, and cutoff before upload and install trigger. New markers use the
  maintenance window instance key. Readiness and cutoff holds before upload
  leave the device pending without recording a window failure.
- Extract the bench wrapper's Git archive from a temporary file. This avoids
  SIGPIPE when macOS `tar` closes the input pipe before `git archive` exits.

### Security
- Register Tachyon session tokens from the login cookie jar before session use.
  Keep one registration per live client until replacement or client collection.
  Collect API-format and registered literal matches before replacement.
  Redact the full span when matches overlap. Login, session reuse, refresh,
  and request behavior are unchanged.
- Pause phased config rollout, auto-enforce, and automatic config rollback
  on the server for safety. Keep status, history, stop, manual push, restore,
  snapshots, diff, and drift reports available.
- Register generated Manager API tokens with the log sanitizer before hashing
  or storage. Existing output handlers redact these values in diagnostics.
  Retain at most 100 token literals; a fixed-format fallback redacts older
  tokens. Inbound Cookie and Bearer credentials are not registered. Token
  generation, storage, expiry, scopes, authentication, and one-time response
  behavior are unchanged.
- Documented current Manager session, API token, OIDC ID token, and Tachyon
  device session token storage, expiry, refresh behavior, log paths, and
  `register_secret` coverage. Manager session registration is already in place
  through [#519](https://github.com/sixtyops/manager/pull/519) for issue
  [#518](https://github.com/sixtyops/manager/issues/518). Full API-token
  registration remains open in [#578](https://github.com/sixtyops/manager/issues/578).
  Tachyon device-token registration remains open in
  [#579](https://github.com/sixtyops/manager/pull/579). This inventory changes
  no runtime behavior.

### Removed
- Removed `updater/devmode.py` and `SIXTYOPS_DEV_MODE`. `./dev.sh` now seeds
  sample devices with `scripts/seed_dev_data.py` and runs the real poller.
  Seeded devices use RFC 5737 documentation addresses, so the poller cannot
  reach a real device. Connection errors in the log are expected.
  After login, the first-run setup page shows once. Local login stays admin/admin.
- Removed `GET /api/uptime/device` and `GET /api/uptime/events`, plus their
  exclusive database read helpers. Requests that pass unchanged middleware
  return 404, and OpenAPI omits both paths. External API callers are unknown.
  Fleet uptime, its release-validator check, event storage, poller writes and
  cleanup remain unchanged. This is an API compatibility break.
- Removed `POST /api/quick-add`. Requests now return 404, and OpenAPI omits
  the route. This removes an enrollment entry point that could create a site,
  store AP credentials, start an AP poll, and broadcast scheduler status.
  Other registration routes, stored data, schema, and device code are unchanged.
- Removed the unused read-only `/api/reports/update-summary` and
  `/api/reports/fleet-status` routes and their exclusive database query helpers.
  Both routes now return 404 and are absent from OpenAPI. Tables, stored data,
  CSV exports, uptime, `/api/fleet-status`, and authentication remain unchanged.
- Removed five unused read-only GET routes under `/api/analytics/`: `summary`,
  `trends`, `models`, `errors`, and `reliability`. These routes now return
  404 for authenticated callers and are absent from OpenAPI. Stored data,
  database query helpers, uptime routes, report export, and authentication
  remain unchanged.

### Fixed
- Config push jobs retain a sanitized Tachyon error and report whether a device
  rejected the dry-run or apply request. Passwords, hashes, usernames, and
  addresses are removed from the recorded device message.
- Users templates now add missing users and keep every existing device user.
  Preview, push, rollout resume, and auto-enforce reject entries that change
  an existing user or name the Manager login user. Stored password hashes
  use the compliance comparison rule. The merge hashes only added users.
  Template applies preserve existing password fields, including plaintext,
  through the device client. Password rotation stays out of scope.
- Keep scheduled firmware job and wave admission paused until the operator records
  `scheduled_rollout_safety_ready=true` after the required safety fixes and bench
  proof. Show the safety reason next to Auto-Update. Keep manual per-device
  updates available. Read current readiness before scheduled admission and each
  queued reboot, upload attempt, retry, or install; finish recovery for submitted
  operations.
  Count smoke-test warnings and exceptions as device failures
  and request job cancellation.
- Hold firmware updates before the pre-update reboot and flash until the exact
  source and target builds and artifact SHA-256 values are qualified for the
  device family, role, management VLAN, DHCP/static mode, and recovery case.
  Missing artifact or management evidence keeps the device held.
  Scheduled and manual jobs use the same gate. The qualification table starts
  empty. The device UI shows the hold reason. Approved named bench plans permit
  only their listed lab devices and transitions on explicit manual requests.
- Config templates now check credential keys at any depth. A key that ends
  in `password`, `secret`, or `key` accepts only a non-empty string. An empty
  string means "no change": the manager removes that leaf before the merge,
  so the device keeps its value. Null, an object, a list, a number, or
  true/false at such a key returns a 400 error that names the path. Before
  this fix, the merge could write null over a device credential. SNMP
  templates with v3 off, RADIUS templates, and Users templates still save.
  Stored templates with a bad value now fail preview, push, and rollout with
  the same error.
- Config-template safety checks now find protected paths at any depth.
  Save, preview, push, rollout resume, and auto-enforce reject any fragment
  that writes `network`, `ethernet`, `wireless.radios`, or `wireless.zones`
  anywhere in the tree, including inside list items. They also reject a
  `wireless` key with a non-object value and any non-object fragment.
  Shipped SNMP, RADIUS, Users, NTP, discovery, syslog, and watchdog templates
  still pass. Part of #310.
- After existing middleware and role checks, config-template create and update
  routes reject non-object request bodies and decoded fragments with HTTP 400
  before template writes. Valid objects and JSON-encoded objects keep their
  existing behavior. Authentication, CSRF,
  encryption, and device execution are unchanged. Existing malformed rows are
  not repaired or migrated.
- Config-poll fetch exceptions now appear at WARNING level in application logs.
- Config snapshot storage supports `poll`, `pre_push`, and `post_push` types.
  Routine pruning preserves explicit `pre_push` rows outside the ordinary cap.
  Encrypted CSV backups preserve types; legacy rows and CSV default to `poll`.
  Current app and poller callers remain untagged. This storage prerequisite
  does not protect their before-write snapshots. Older code can resume pruning;
  code revert cannot recover deleted rows. Protected rows have no size limit.

### Security
- Tachyon curl requests send cookies and request bodies through stdin.
  Login, config writes, and firmware uploads keep secrets out of process
  arguments. Curl failures report exit codes without raw stderr or payloads.
  Config request failures return a fixed error and HTTP status to prevent
  device responses from exposing submitted secrets. HTTP 200 responses with
  an `error` field also fail without returning the device error text.
- Template listing returns an explicit HTTP 409 for malformed stored JSON or
  non-object payloads. It returns row IDs and field names, with no payload or
  partial list. This prevents legacy encoded Users forms from returning
  plaintext passwords. Existing rows are not repaired. The browser shows an
  unavailable list instead of an empty successful list. A successful save and
  failed reload are reported separately, without a write retry.
- Config-template routes normalize JSON-encoded `form_data` objects before
  existing password hashing and response masking. Malformed JSON and
  non-object form data return HTTP 400 before template writes. This prevents
  encoded Users forms from returning plaintext passwords and invalid form
  text from breaking template listing. Optional empty values retain their
  behavior. Existing malformed rows and past exposures are not repaired.
- New installer-generated systemd units set `NoNewPrivileges=true` and
  `PrivateTmp=true` for Docker/Compose client processes. Existing installed
  units do not change. This does not establish Docker daemon or container
  isolation; runtime enforcement still needs an authorized host check.
- Output handlers redact raw, Python repr and JSON forms of already registered
  log secrets. Each raw value supplies at most four deduplicated literal forms.
  Logging does not add registry values. Arbitrary encodings and unregistered
  secrets remain outside this coverage.
- Config-template form data is encrypted at rest with the existing Fernet key.
  Startup converts legacy plaintext rows. Older readers cannot read the migrated
  form data; a code revert alone is not a compatible downgrade. An older-code
  restore needs a verified pre-migration database and its matching key. This does
  not encrypt old backups or cover other secret stores.
- Application and syslog output redact ordinary and percent-encoded HTTP(S)
  URL userinfo. Webhook error logs also redact the known configured credentials,
  including raw spaces and quotes, in a short-lived logging context. Diagnostic
  context remains outside the generic URL match. Known credential literals are
  hidden during webhook error logging. Request authentication is unchanged.
  No request credentials enter the process-lifetime registry. Other path/query
  tokens, standalone headers and session values remain outside this coverage.
- Manager registers locally generated session IDs before persistence and valid,
  nonexpired stored session IDs before returning them. Existing output handlers
  redact these values in messages and exceptions. Unknown cookie values and
  arbitrary Bearer values are not registered. Authentication and stored rows
  are unchanged. This closes an injected-diagnostic registration gap, not an
  observed authentication log leak. API and device token coverage remains open.

### Added
- Application and syslog output handlers now redact the credential suffix of
  canonical `https://hooks.slack.com/services/...` URLs, including encoded
  paths, queries, fragments, and exception text. The static matcher does not
  add URLs to the secret registry. Other destinations and fully encoded URLs
  remain outside this protection.
- Application and syslog output handlers now redact registered literal secret
  values, including exception text. Registration now covers loaded/generated
  storage Fernet keys, plaintext passed through password encryption/decryption,
  legacy device password reads, known secret-setting reads, and CSV backup
  import/export passphrases and derived Fernet keys. Logging is configured
  before application imports and database initialization. Values remain in the
  registry for the process lifetime; duplicate reads do not add entries.
  Matching is literal and starts at these hooks. Nested secrets in config JSON,
  other credential sources, and session/API/device tokens outside these hooks
  remain uncovered. No inbound bearer registration is added.
- Local login locks a username for 60 seconds after 10 failures in 60 seconds.
  The response shows the remaining wait and includes `Retry-After`. Each lock
  writes an audit entry. The existing source IP limit still applies.
- Clients (CPEs) the manager **can't sign into** — because they use different
  login credentials than their access point — now show a clear amber
  **"Can't sign in"** badge on their row, distinct from being offline. The
  detection already existed but was invisible, lumped in with offline devices;
  now you can tell at a glance which clients we simply can't manage.
- A **Download** action on Config Snapshot Recycle Bin entries. When a CPE is
  decommissioned (or pruned after going offline) its last config is retained
  here, labeled with the customer name — you can now download it as a
  device-restorable `.tar` and upload it onto the replacement through the
  device's own web UI, without needing to reach the dead unit.
- Auto-downloaded firmware is now **verified against the vendor's published
  checksum** before it can ever be flashed. When Tachyon lists an MD5 for a
  release, a download whose contents don't match is rejected outright (it never
  becomes the update target); when no checksum is listed, the existing size
  checks still apply. Each accepted file is also fingerprinted and **re-checked
  at flash time** — the same integrity guard manual uploads already get — so a
  file that gets corrupted on disk during the days-long canary soak is caught
  before reboot.
- A **read-only API token runbook** (`docs/readonly-api-token.md`). It shows
  how to create, activate, verify, rotate, and revoke a `read`-scoped token for
  a reporting or monitoring service, without exposing the token value.

### Changed
- The poller reuses a CPE session for at most ten minutes after login.
  Each poll checks the token without a new login. Reading the cache does not
  extend its lifetime. At ten minutes, the next probe uses current credentials.
  An expired token also forces a new login. This reduces device audit events
  while keeping credential checks bounded.
- **Updates refuse to run if any device's firmware family is missing.** If a
  selected batch (or a scheduled wave) includes a device whose platform —
  TNA-303L or TNS-100 — has no matching firmware file chosen, the update now
  stops before anything is flashed and tells you exactly which family and devices
  need a file. Previously such a device could be skipped or, in some paths, sent
  the wrong platform's image. Nothing partial runs: pick the missing file in
  Settings and retry.
- **Devices on newer-than-target firmware are now shown as "On newer firmware"**
  instead of being lumped in with "Current." When downgrades are allowed, these
  devices get a clear downgrade action. Fleet status also no longer counts a
  device as up to date against a target whose firmware file is missing,
  incomplete, or unverified.
- **Simpler, safer auto-updates: the canary phase is gone.** Auto-update now rolls
  new firmware to the fleet in 10% → 50% → 100% waves (one per maintenance window)
  and **stops the whole job the instant a device doesn't come back online** — the
  first 10% wave is the canary. The old "Canary Hold" is now the **Firmware Hold**:
  newly released firmware waits a configurable number of days before the fleet
  auto-updates to it, and the hold **clears early once a device is confirmed working
  on it** (update one device yourself to test it, then the fleet follows). Holds are
  per model, so confirming one model never releases another. Devices waiting on a
  hold now show an **"On hold"** status. **Clicking Update Firmware always skips the
  hold** — that's how you test new firmware on a device you pick. This removes the
  dedicated-canary picker and the manual "run canary now" control.
- **The bottom status bar can now be grabbed and dragged.** Drag it up to open
  the schedule panel to any height, or drag it down to close — anywhere on the
  bar works, not just the thin divider. Clicking the bar still toggles it, and
  the panel remembers its height.
- **Refreshed dashboard look.** IBM Plex typeface (self-hosted, no CDN), a
  single teal accent matching the SixtyOps brand, clearer keyboard-focus
  outlines, and consistent status colors — blue now always means "scheduled
  or in progress", never a button. Numbers in tables no longer shift as
  they update.

### Fixed
- Live configuration snapshot reads and count pruning use the higher snapshot ID
  when timestamps match. Timestamp order stays primary. This
  prevents tied snapshots from selecting or retaining an older inserted row.
  It does not recover snapshots already deleted by pruning.
- Backup restore rejects corrupt or empty SQLite snapshots before replacing the
  current database or encryption key. Rejected archives remain available.
- Small teal website links and the 404 return button use darker existing teal
  shades for readable text. The logo and general palette are unchanged.
- Website menu and FAQ controls announce their expanded state and linked panels.
  Escape closes the mobile menu and returns focus to its button.
- Website telemetry copy now states the administrator opt-in and separate
  environment kill switch. Telemetry behavior is unchanged.
- Filled primary buttons use darker teal backgrounds for readable white text
  on the dashboard, login, and setup pages. The general accent stays unchanged.
- About now distinguishes unchecked or failed update checks from a verified
  current version. Invalid or unavailable status no longer claims the app is current.
- App Settings tabs wrap when space is limited. All five tabs stay inside the
  dialog on mobile screens.
- App Settings now has a named dialog and close button. Opening it moves focus
  inside. Tab and Shift+Tab stay inside visible, enabled controls. Escape or
  pointer close returns focus to the Settings and account menu button.
  While a confirmation dialog is open, Settings leaves Tab and Escape to it.
  Tab and Escape still work after a list refresh removes the focused control.
- Dashboard broadcasts now use a connection snapshot. A client that connects
  or disconnects during a send no longer aborts the broadcast. Joining clients
  receive their initial state and subsequent broadcasts. Authentication, send
  timeouts, failure pruning, and message formats are unchanged.
- Application self-updates now require a healthy retained recovery image and
  a watchdog. Known failed initiation clears pending state and attempts to restore
  staged source. Lost launch acknowledgements retain pending/recovery state and
  block retries until host reconciliation; daemon absence alone is not proof
  of rejection. Watchdogs handle build and partial swap failures explicitly
  and attempt to restore the prior immutable image. Recovery failures retain it and
  report failure. Acknowledged failures permit retry only after exact stopped
  watchdog, healthy prior image, restored source, and cleanup verification.
  Time or a version match cannot clear pending state. Initiation and status
  reconciliation share a lock in the shipped single-worker app. Isolated
  fake-command tests do not prove host or data recovery.
- Return expired sessions to the login screen when an API request or WebSocket reports an authentication failure.
- **A scheduled wave can no longer be silently skipped when its job fails to
  start.** If starting a wave failed (for example, a missing-family firmware
  refusal), the wave's devices could be left marked "pending" and then excluded
  from the next attempt, letting the rollout advance or complete without ever
  flashing them. Devices are now enrolled only after the job actually starts, so
  a failed start retries cleanly next window.
- **AP/site updates now flash the attached CPEs you included, every time.** When
  a manual update covered an AP and its CPEs, a CPE whose build merely *parsed* as
  newer than the selected firmware (with downgrades off) was silently skipped —
  so an explicit "update this AP and its CPEs" could quietly do nothing or run
  only part of the set. CPEs now follow the same rule as the AP: push the picked
  firmware unless the CPE is already on that exact build.
- **Existing firmware files stay selectable after an upgrade.** On upgraded
  installs, firmware already on disk could be treated as "unverified" and dropped
  from auto-selection and the fleet's target version. These files are now
  fingerprinted during migration, so they remain deployable and gain the same
  flash-time integrity check as freshly downloaded firmware.
- **CPE signal now matches the number shown on the device's own pages.** A link
  could read several dB worse in the manager than on the Tachyon device itself
  (e.g. −60 dBm here vs −54 dBm on the device) because we headlined the
  `combinedSignal` field; the device headlines `rxPower`, which reads lower only
  on the subset of links where the two disagree. The manager now prefers
  `rxPower` everywhere — the signal, the ▲/▼ margin, the rain/reliability
  health, and the post-update smoke check all agree with what an installer sees
  on the device, so a healthy link is no longer flagged low (which could fail or
  cancel a rollout and hold back the firmware).
- Signal values and firmware versions now render consistently: signal is shown
  with no decimal (`−54 dBm`) in every place, and firmware reads `1.12.3 r55002`
  across APs, switches, and CPEs (including the Version filter) regardless of the
  raw string the device reports.
- Config-tar download (`/api/configs/{ip}/download/{config_id}`) again writes the
  `CONTROL` file as the bare device platform string (e.g. `tn-110-prs`, or
  `tam-110-prs` for the TNA-303L-65) with no trailing newline — the exact format
  the device's own web-UI config upload accepts. #43 had wrapped it in a
  `key=value` manifest for a manager re-import that never shipped, which silently
  broke the download → device-restore round-trip. The platform string is now
  resolved per model, and the download refuses (422) rather than emit a guessed
  one that the device could reject or mis-apply.
- **Clicking "Update" on a device now always flashes the firmware you picked.**
  Before, a manual update could quietly do nothing — the button second-guessed
  your choice and skipped the device if it looked like it might already be up to
  date (which misfired between closely-numbered builds, e.g. one beta to the
  next), showing only a brief error that read as "nothing happened." Now an
  explicit update on a device pushes the selected firmware unless that device is
  already on the exact same build, in which case it says so plainly instead of
  failing. If no firmware matching the device's model is selected, you get a
  clear message naming the model instead of a silent no-op.
- The in-app updater's **"run these commands on the host" fallback now
  matches how the manager was installed.** Image-based (`docker run`)
  installs are given `docker pull` + recreate steps instead of `git`
  commands that can't run without a source tree, the host repo path is
  discovered rather than assumed, and the copy-paste block is hardened so
  the steps paste safely even when the install path is unknown (#256).

### Security
- The development **sample-data seeder no longer plants a login or turns on
  automatic updates.** Previously a leftover `SEED_DATA=1` (a dev-only flag)
  could hand a real install a known admin password, skip first-run setup, and
  enable auto-updates. Seeding now adds sample devices only, refuses to run
  against an already-configured install, and warns that it is development-only.
  Sign in via first-run setup as normal.

## 1.4.0 - 2026-06-10

### Added
- Rollouts now **skip the canary step when the firmware is already proven on
  your fleet.** If healthy same-model devices are already running the target
  version, a new rollout goes **straight to the 10% wave** (and a rollout already
  past canary skips the multi-day soak) — the canary's whole purpose, proving the
  firmware on real hardware, is already met. Phases still advance one per
  maintenance window (no cascade), it's scoped per device model, and the skip is
  recorded honestly — a status note and a schedule-log entry naming the proven
  peers — never a silent jump.
- Post-deploy operator checklist at `docs/post-deploy-checklist.md`: ten-item, five-minute smoke test the operator runs after install (admin login, site, AP, poll, config compliance, notification test, audit log via API, backups decision, HTTPS, update channel). Audit-log step uses `curl` against `GET /api/audit-log` and links forward to #136 for the in-UI panel. Linked from the README's Quick Start pointer and Documentation section (#122)
- Operator quickstart at `docs/quickstart.md`: ~10-minute install-to-first-device walkthrough (install → first login → setup wizard → first tower site → first AP → first poll). Screenshot placeholders only this pass; real captures land in a follow-up. Linked from the README's Quick Start and Documentation sections (#123)
- Troubleshooting one-pager at `docs/troubleshooting.md` covering the top five operator failure modes (device unreachable, RADIUS auth, hung update jobs, SSL renewal, SFTP backup) with symptom → diagnose → recover for each. Linked from README's Documentation section and the in-app About panel footer (#124)
- Switch → AP topology cascade: APs are now nested under their upstream switch in the device tree, with a port badge showing the switch port they're connected to (ordered by port number)
- OIDC admin group mapping: configure an "Admin Group" in SSO settings to auto-promote members to admin role on login
- Role badge in the header shows the current user's role; write-operation UI (Add Devices, delete, bulk actions) is hidden from viewer accounts
- Viewer UI is now consistently read-only across the Updates/Config drawers and the Settings modal: toggles, schedule inputs, firmware selectors, config policies, notifications, RADIUS, backup/restore, and HTTPS controls are visibly locked rather than appearing editable. Action buttons (Save, Upload, Push, Resume/Cancel, Check Compliance) are hidden. When a write does land on the server (e.g. via a stale tab), the inline status now reads "Read-only access — ask an admin" instead of the generic "Save failed"
- Initial config priming: devices without a cached config are polled on the next poll cycle instead of waiting until the 4 AM daily run, so compliance works from day one
- Check Compliance now triggers a fresh config poll (`?refresh=true`) with visible "Polling devices…" feedback instead of reading stale cache
- NTP server defaults (132.163.97.1 and 129.6.15.28) in the config template editor; toggle stays off by default
- Toast notification CSS (fixed top-right, typed color borders, slide-in) — previously toasts rendered as unstyled plaintext in the page body
- Last-admin / self-delete guards on the Local Users table (disabled button + tooltip)
- Config snapshot recycle bin: deleting a device now soft-deletes its config history rather than orphaning rows. Deleting an AP also cascades to its CPEs' snapshots. A new "Config Snapshot Recycle Bin" panel in the Config drawer lets admins restore or permanently purge entries
- MAC-based config-history auto-rebind: when a managed device's IP changes (DHCP renumber, replacement at the same MAC), its prior config history is automatically re-linked to the new IP. The UI surfaces a toast and refreshes when this happens
- Manager backup export now includes device config snapshots and the recycle bin (Fernet-encrypted with the same passphrase). Re-import is idempotent on `(ip, fetched_at)` so DR no longer resets config history
- `device_configs.config_json` is now Fernet-encrypted at rest with the same key (`data/.encryption_key`) used for device passwords (#35). Configs typically contain RADIUS shared secrets, WPA PSKs, SNMP communities and 802.1X creds; previously these sat in plaintext in SQLite, so anyone with read access to the DB file could lift them. Existing rows are migrated in-place on next startup (idempotent — checks for the Fernet `gAAAAA` prefix). The `config_hash` column stays plaintext so change-detection queries (`get_latest_config_hash`) remain cheap. Backup tar export still re-wraps with the export passphrase so DR works across managers with different storage keys

### Changed
- The firmware list now **flags problem files**: a build that looks
  **incomplete** (much smaller than the platform's other firmware — a likely
  truncated download) and **duplicate** copies of the same version, so they're
  easy to spot and remove with the Delete control (#222).
- Firmware files can now be **removed from the UI**: each version pill in App
  Settings → Firmware has a hover **×** that deletes the file (with a confirm),
  so duplicate / superseded / corrupt files no longer need shell access. The
  version a model is pinned to is guarded — switch the selection first (#221).
- The **Start Firmware Update** confirmation dialog now names the firmware
  version(s) it will flash (e.g. "Target firmware: 1.15.0 r55142"), resolved
  per device model, so operators can confirm the target before a reboot (#216).
- API tokens with the `read` scope are now enforced read-only: any write
  (`POST`/`PUT`/`DELETE`/...) — and side-effecting `GET`s such as
  `/api/config-compliance?refresh=true` — are rejected with `403`,
  regardless of the owning user's role. Previously the scope was recorded
  but never checked. `docs/api.md` documents the behaviour (#203).
- The rain-climate selector moved from the global top header into the
  signal-health chart's **Rain fade** toggle segment, which always shows
  the active climate (it colours both views). The segment keeps a stable
  desktop size but shrinks inside narrow cards, so the toggle does not
  overflow or jump when switching views or changing the climate; clicking
  it while Rain fade is active opens the region dropdown (upward).
- Removed the subtitle under both chart titles. They were verbose and
  duplicated information already on screen — the rain threshold is drawn
  as on-chart annotation lines and shown in the toggle's climate label,
  and the distance caption just restated the axes.
- `release.yml` now publishes a floating `ghcr.io/sixtyops/manager:dev`
  tag on every pre-release push, alongside the version tag. `:latest`
  continues to track only stable cuts. The marketing site's docker
  install snippet uses `:dev` so it no longer needs a per-release
  edit (#180).
- The repo and the `ghcr.io/sixtyops/manager` container image are now
  public, and the self-update path no longer requires a GitHub PAT. The
  release-check API call hits `api.github.com` anonymously by default;
  if `SIXTYOPS_GH_TOKEN` is set in the environment it is still sent
  (raising the per-IP rate limit from 60 to 5000 req/hour), but it is
  no longer mandatory. Operators who set the token under the previous
  release can leave it in place — it is now opt-in headroom rather
  than a requirement. New installs need nothing.
- Added an `LICENSE` file at the repo root containing the canonical
  Elastic License 2.0 text plus a copyright header identifying the
  licensor as "Isaac Olson, doing business as SixtyOps." README already
  pointed at this file; the link is now live (#125).
- The `pull_request`-triggered Actions lanes (`ci`, `install-smoke`,
  `auto-label`) now run on GitHub-hosted `ubuntu-latest` runners
  instead of the self-hosted lab runner. Fork PRs no longer need
  approval to run lint/test/build, and the lab runner is no longer
  reachable from arbitrary contributor code. The `dev-hardware` lane
  stays on the self-hosted runner but skips fork-PR runs entirely
  (no lab access from untrusted code; no useless red checks).
- External time validation no longer consults `worldtimeapi.org`. That
  endpoint started timing out on roughly every request (>1 fail per
  minute observed in our dev environment in 2026-05), and `timeapi.io`
  — the existing fallback — was always picking up the work anyway.
  `get_external_time` now goes straight to `timeapi.io`. No setting
  change required (#163).
- `config_enforce_hour` is now explicitly seeded to `"4"` on fresh
  installs. The poller already defaulted to 4 AM local when the row was
  absent (`poller.py:801`), but a missing row made the value invisible
  in the settings table to anyone inspecting the DB directly. Behaviour
  unchanged; just visibility (#166).
- "Firmware quarantine" is now "Canary hold," and the hold no longer blocks
  the whole rollout — it only gates the canary→pct10 advance. The canary
  phase itself now runs immediately, so a newly-uploaded firmware gets
  soaked on the configured canary AP instead of sitting unused for a week.
  Setting key renamed from `firmware_quarantine_days` (default 7, min 0)
  to `firmware_canary_hold_days` (default 6, min 6); operator-set values
  are migrated automatically on startup and clamped to the new minimum.
  WebSocket scheduler status field renamed from `quarantine` to
  `canary_hold`; firmware-files API renamed `quarantine_*` fields to
  `hold_*`. UI state label is "Running" with a per-rollout countdown
  ("Holding 3d 12h more") instead of a top-level "Scheduled" badge.
- Updates tab clarifies "when next" for both the fleet and individual devices. The Auto-Update status badge collapses to four user-facing labels — **Off**, **Scheduled**, **Updating**, **Paused**, **Up to date** — replacing the eight internal terms (Idle, Waiting, Blocked, On Hold, No firmware, All current, …) the badge used to surface. Each Scheduled/Paused state shows a concrete subtitle ("Next: tomorrow at 3:00 AM" or the block reason) instead of the abbreviated `3:00-4:00 on tue,wed,thu` window string. Hovering the orange ↑ on a device row now shows that device's next expected attempt ("Next attempt tomorrow at 3:00 AM — click to update now"), computed from its rollout phase, the maintenance window, and any firmware-quarantine hold. Internal scheduler state names are unchanged, so logs and `schedule_log` history are unaffected
- Config auto-enforce can now auto-rollback the last enforce phase when the post-enforce re-poll shows mass failure. New setting `config_enforce_auto_rollback_threshold_pct` (default `0` = off, range `0-100`). When non-zero, after the post-enforce re-poll the percent of last-phase devices still non-compliant is compared against the threshold; if exceeded, each affected device's pre-enforce snapshot is pushed back and the action is logged with `phase=rollback`. A `config_enforce_status` event with `status="rolled_back"` is broadcast so operators see what happened. The pre-enforce snapshot already existed for manual `/api/config-push/rollback/{ip}` — this just closes the loop automatically (#50)
- Config auto-enforce now classifies canary failures and retries transient ones (login failed, fetch-config failed) up to `config_enforce_canary_retry_count` times (default 1, range 0-3) before declaring the canary failed. Policy failures (dry-run rejected, apply failed) still stop the run immediately — they're the signal canary is meant to catch. The `config_enforce_log.error` column now prefixes the message with `"transient: "` or `"policy: "`, and exhausted retries append a `(N/N retries)` suffix so the audit trail makes sense (#49)
- Config auto-enforce now defers when an immediate `/api/config-push` job is in flight, in addition to the existing rollout check. Closes the race where a 4 AM enforce run could overwrite an operator's manual change by acting on cached compliance data. The skip is broadcast as a `config_enforce_status` event with `status="skipped"` so it shows up in the audit trail (#48)
- API documentation routes (`/docs`, `/redoc`, `/openapi.json`) are now auth-gated and serve locally-vendored Swagger UI / ReDoc assets instead of `cdn.jsdelivr.net`. Two issues addressed in one change: (1) browser content blockers were silently dropping the default FastAPI HTML's CDN script tags, leaving the doc pages blank — same root cause as the Chart.js vendoring fix. (2) Anonymously-accessible docs were leaking the full API surface (every route, request/response schema, validator constraints) to anyone who could reach the manager. New `static/vendor/swagger-ui.css` (155 KB), `static/vendor/swagger-ui-bundle.js` (1.4 MB, swagger-ui-dist 5.21.0), `static/vendor/redoc.standalone.js` (911 KB, redoc 2.5.0). The schema content itself is unchanged
- Config push rollouts now put the "advance" affordance on the **next** phase pill instead of the just-completed one. After canary finishes, the 10% pill lights up with a pulsing blue background and explicit "Tap to push" copy — instead of the previous design where the canary pill became clickable with only a 1-pixel inset shadow and a hover-tooltip nudge. Operators were missing the affordance entirely and assuming the next phase would auto-run. For 1-device rollouts (no later phase has any devices), the current pill remains clickable with "Tap to finish" copy and walks straight through the empty phases via PR #88's empty-phase logic
- Signal health classification tightened to match the network's actual operating envelope: Strong (≥ −60 dBm), Low (−61 to −65 dBm), Marginal (< −65 dBm). Was Strong (> −65), Low (−65 to −75), Critical (< −75) — much more lenient than the network actually performs at. The Signal vs Distance chart's reference dotted lines now sit at −60 (Strong/Low boundary) and −65 (Low/Marginal boundary) instead of −65 and −75. The "Critical" tier was renamed to "Marginal" everywhere it surfaces (chart legend, per-row signal coloring, CPE status tooltip — internal CSS class `signal-critical` kept for diff size). `SignalHealth.GREEN/YELLOW/RED` API values are unchanged so external consumers keep working
- Auto-update default `allow_downgrade` is now `true` (was `false`) and default `min_temperature_c` is now `-4` (was `-10`, i.e. ≈14°F → 25°F). New installs will pre-fill the System > Updates drawer with the safer "Weather Guard < 25°F" cutoff and downgrades enabled by default. Existing installs are not affected — these defaults only seed on a fresh DB via `INSERT OR IGNORE`
- Config tab "Last Backup" column renamed to "Last Checked" and now reads from `devices.last_config_poll_at` / `cpe_cache.last_config_poll_at` (the per-device poll-outcome timestamp added in PR #67) instead of `device_configs.fetched_at`. The old column was misleading: `fetched_at` only advances when a *new snapshot row is inserted*, which the poller skips when the config hash is unchanged — so a successfully-polled fleet whose configs hadn't drifted showed dates weeks behind the present. The cell tooltip still surfaces the last config-change date, and a `⚠` glyph appears when the most recent poll outcome was non-`ok`. `/api/configs` gains `last_polled_at`, `last_poll_status`, `last_poll_error` fields per device
- `GET /api/config-compliance` per-device `checked_at` now reflects the last successful config poll (`devices.last_config_poll_at` / `cpe_cache.last_config_poll_at`) instead of the snapshot's `fetched_at`. Same root cause as the "Last Checked" column rename above — `fetched_at` only advances when the config drifts, so the compliance summary's "last checked" date on a successfully-polled fleet stayed frozen at whenever each device's config last changed. Falls back to `fetched_at` for legacy rows that pre-date per-device poll-outcome tracking
- Chart.js (Signal vs Distance dashboard chart) is now vendored at `static/vendor/chart.umd.js` (pinned to v4.5.1) instead of loaded from `cdn.jsdelivr.net`. Some browser content blockers were silently blocking the CDN request, leaving the chart blank with `ReferenceError: Chart is not defined` in the console. Vendoring eliminates the dashboard's only third-party runtime asset dependency
- `docker-compose.yml` now publishes ports through env-overridable defaults: `${BIND_IP:-0.0.0.0}:${HOST_PORT:-8000}:8000` and `${BIND_IP:-0.0.0.0}:${RADIUS_HOST_PORT:-1812}:1812/udp`. Default behavior is unchanged (binds `0.0.0.0:8000` and `0.0.0.0:1812/udp`). Operators on multi-tenant hosts can now set `BIND_IP=<host-ip>` / `HOST_PORT=<port>` / `RADIUS_HOST_PORT=<port>` in their environment instead of hand-deleting the upstream `ports:` block — which would leave the working tree dirty and break the in-app self-update path on every release
- Manual config push (`/api/config-push` and `/api/config-push/preview`, including phased rollouts) now honors each template's `device_types` filter — an AP-only template targeted at a switch is reported as "skipped" in preview and silently bypassed at apply, instead of being merged into a config it doesn't belong in. The push job and rollout state expose a new `skipped` counter alongside `success`/`failed`.
- Config tar download (`/api/configs/{ip}/download/{config_id}`) now writes the CONTROL file as a `key=value` manifest (`hardware_id`, `fetched_at`, `config_hash`, `manager_version`) instead of just the bare hardware id, so a future re-import path can verify the snapshot's origin and integrity
- Bridge/FDB table polled from Tachyon switches on each poll cycle to maintain AP-to-port mapping
- Chassis connector replaced with inline `eth[n]` port badge on nested AP rows (cleaner, no orphaned line art)
- System > Updates panel normalized into a label/control grid; RADIUS Server stat cards removed; RADIUS Clients & Logs rewritten for clarity; About panel redesigned with inline version chip

### Fixed
- **Backups can now actually be restored onto a new machine.** The automatic
  backup now includes the security key that unlocks saved device passwords, so
  restoring onto a fresh host brings back a manager that can reach your devices —
  previously the key was left behind and every saved password came back
  unreadable, with no warning. Because backups now contain that key, the setup
  screens say plainly to treat each backup as sensitive and send it only to an
  SFTP location you control. (Older backups without the key still restore the
  database.)
- The **canary soak** now lasts exactly the configured number of days. It was
  being measured against the wrong clock (the canary-completion time is stored
  in UTC, but it was compared as if it were the operator's local time), so the
  hold ran longer than set — about 5 hours extra in US Central — which could
  push the next rollout phase past the maintenance window it should have run in.
- The rollout status no longer **mislabels a canary soak as actively updating.**
  While the soak holds the next wave, the status bar now reads **"Soak test"**
  with the hold countdown shown on the 10% step (previously it showed "Running"
  with the step lit as if devices were flashing). The countdown reflects the
  actual fleet soak, and when the soak is waived (firmware already proven on the
  fleet) the bar says so instead of silently advancing.
- Changing firmware selection via the generic settings API (PUT), or deleting
  the firmware a model currently updates to, no longer leaves the scheduler
  pointed at a stale or missing file — the target is re-derived immediately
  (#229/#232 follow-up).
- Firmware version pills no longer wrap awkwardly (e.g. `1.15.0` / `r55142`
  split onto two lines next to the BETA badge). The picker row now wraps
  between pills, and each pill stays on one line (#224).
- Choosing a specific firmware version in **App Settings → Firmware** now
  sticks. Previously, saving immediately re-ran auto-selection, which
  overwrote the choice with the newest available build (the latest beta when
  beta was enabled), so a deliberately pinned older/known-good version silently
  reverted on the next refresh — and again on every firmware check. Each device
  family now has an explicit **Latest** option (tracks the newest build, the
  default) versus a pinned version that auto-selection leaves alone. A pinned
  build that goes missing on disk falls back to Latest so the scheduler never
  targets a file that isn't there.
- Devices being updated no longer **vanish from the table mid-flash**, and the
  row now shows **live progress** — the current stage (uploading / installing /
  rebooting / verifying) and an elapsed timer — driven by the server's
  per-device broadcasts. Previously the spinner was cleared on every topology
  poll and a rebooting CPE could drop out of the inventory entirely (#219, #220).
- AP/CPE firmware updates no longer falsely report **"Device did not come back
  online."** A major-version upgrade flashes the 60GHz modem *after* the OS
  reboot, so recovery can exceed the old 300s wait; the AP/CPE reboot window is
  now 600s (devices still come back the moment they respond). A device that
  returns on a *different* IP via DHCP is a separate follow-up (#217).
- Firmware updates now **fail closed** for unrecognised device models: a model
  with no firmware mapping (e.g. a TNA-305 before Platform 3 support) is refused
  at flash-time validation instead of being allowed to flash another platform's
  image. Mapped variants such as TNA-303L-65 are unaffected (#215).
- The firmware auto-fetcher now **rejects truncated/corrupt downloads** instead
  of silently accepting a partial file. A transfer shorter than its advertised
  `Content-Length`, or far smaller than the platform's other on-disk firmware
  (e.g. a 6.7 MB file next to an ~18 MB sibling), is discarded rather than
  renamed into place — so a partial image can never be auto-selected or
  flashed to a device (#214).
- The in-app updater's manual "run these commands on the host" fallback is now
  deployment-aware. Image-based installs (the website `docker run` quickstart)
  were shown `git fetch`/`git checkout` commands that can't run — there is no
  source tree. They now get `docker pull <image>:<tag>` + recreate; git/source
  installs use the discovered host repo path instead of a hard-coded
  `/opt/sixtyops`. The website install snippet is pinned to a version (not the
  floating `:dev` tag), and `docs/deployment.md` now documents the image-based
  install and its update/rollback procedure.
- Cookie-authenticated writes (e.g. the **Check Now** / update buttons,
  saving settings, adding devices) no longer fail with `CSRF: origin
  mismatch` on HTTPS deployments fronted by a reverse proxy or tunnel. The
  CSRF check reconstructed the request scheme and only trusted
  `X-Forwarded-Proto` from a docker-bridge peer, so behind any other proxy
  it compared the browser's `https://` Origin against a reconstructed
  `http://` origin and rejected it. It now compares the Origin/Referer
  **host** against the `Host` header (scheme-independent); cross-site
  requests are still blocked, and HSTS + the http→https redirect prevent
  scheme-downgrade origins.
- Phased firmware rollouts no longer push every device in a single
  maintenance window. The scheduler advanced canary → 10% → 50% → 100%
  back-to-back within one window because nothing gated the *timing*
  between phases (only the device count per phase). Now a rollout runs at
  most **one phase per maintenance window**, and the canary soak is
  measured from when the canary actually completed on your fleet — not
  from the firmware's release date, which could be pre-cleared and give
  zero real soak. The per-window guard is durable (survives restarts) and
  is enforced by a single fail-closed check so it cannot silently
  regress; a `phase_held` event is logged whenever the next phase waits.
- The signal-health **Rain Fade** view was always empty: the Tachyon
  vendor driver wrapped the device client but didn't surface its captured
  AP radio params (`last_radio_params`), so the poller read `None` for
  channel/bandwidth and never computed any CPE's rain tolerance
  (`max_rain_mm_hr` stayed null). The driver now exposes `last_radio_params`
  from its inner client. (Not an auth issue — auth was working.)
- A viewer no longer briefly sees operator/admin-only controls (the "Add
  APs" card, action buttons) flash on screen before their role loads.
  Role-gated UI is hidden until the user's role resolves.
- A viewer's device names are no longer links to the device portal (which
  would 401 and open a dead tab). They render as plain text; right-click
  "copy IP" still works. Operators/admins keep the portal link.
- The signal-health chart's plot area no longer shifts horizontally when
  toggling views — both charts use a fixed y-axis width, so the
  gridlines, dots, and x-axis line up. The Rain-fade toggle segment has a
  stable preferred width, so a long climate name ("Heavy rain") no longer
  makes the toggle wider than a short one ("Dry"), while still shrinking
  on mobile.
- The signal-health chart no longer fails to render (and wedge its
  canvas) when the selected view has no plottable subscribers — e.g. the
  Rain-Fade view with no CPEs reporting both rain tolerance and distance.
  The per-point color callbacks now tolerate an empty dataset, and a
  render error can no longer leave an orphaned chart bound to the canvas.
- The **Signal vs Distance** chart's y-axis floor is back to -75 dBm
  (it had reverted to -85 in the chart rewrite). CPEs drop the link
  around -72 dBm, so the -75…-85 band was dead space that squashed every
  real reading into the top half. The axis now uses the same `SH_SIG_MIN`
  / `SH_SIG_MAX` constants as the detail popover's signal bar, so the two
  can't drift apart again.
- The signal-health chart no longer shifts when switching views or
  changing the climate, at any width. The header is now a fixed height
  (title + a two-line-clamped subtitle) instead of a flex row whose
  summary wrapped below the title depending on text width. The per-state
  counts that lived in that variable-height summary row are folded into
  the chart legend — which also removes a duplicated health key (the
  summary and legend both listed the same three states). The legend now
  shows the **same items in both views** (Reliable / Mostly reliable /
  Unstable / Offline AP), so the shared health key never shifts sideways
  when toggling. The distance-only "MCS1 floor" marker is dropped from the
  legend because it's already labelled on the chart's dashed line.
- The Updates panel no longer shows the next maintenance window twice
  ("Scheduled · Next: …" and "N devices pending · Next: …" in the same
  row). The pending-count pill drops the redundant time when the schedule
  badge already shows it; Paused states keep it (the badge shows the
  block reason there instead).
- Scheduler **Firmware** panel, the **Config** tab, and the **RADIUS** /
  **HTTPS** App Settings panels no longer show a misleading empty state
  (e.g. "No firmware files", or a full column of "—") while their data is
  still loading — they show "Loading…" until the fetch resolves, so a slow
  first paint never reads as missing data. The firmware list is now
  prefetched on page load and renders as soon as its files and settings
  arrive (no longer blocked on the slower vendor-label call), and a
  transient fetch failure self-heals on the next drawer open instead of
  sticking on an empty state.
- Firmware auto-fetcher's release-page parser now writes a per-platform
  warning to `firmware_last_check_error` whenever the Freshdesk article's
  summary table promises a stable or beta release for which no matching
  download link was found. Follow-up to #184: that PR patched one shape
  of regex brittleness, but the *failure mode* — silent miss with no
  operator signal — was still present and would have hidden any future
  vendor-side HTML drift. The Settings > Updates panel already renders
  `firmware_last_check_error` in red, so a future drop will now show
  inline as e.g. "tna-30x: summary table lists beta v1.16.0 but no
  matching download link was found" instead of leaving the operator to
  notice that `selected_firmware_30x` hasn't moved.
- Firmware auto-fetcher no longer silently drops a Freshdesk release when
  the vendor's version-summary table renders the version cell with a stray
  leading character. The tna-30x "Latest beta" cell on Freshdesk has been
  rendering as `v.1.15.0 beta-1`; the prior regex captured `.1.15.0` from
  the table cell while the download-link parser captured `1.15.0`, so the
  literal-equality compare in `_scrape_page` dropped the beta link and the
  beta firmware was never downloaded or selected even with
  `firmware_beta_enabled=true`. `RE_VERSION_TABLE` now anchors on the
  first digit and a new `_normalize_version` helper strips
  leading/trailing dots and whitespace before comparing. Behaviour
  otherwise unchanged.
- Secret-bearing rows in the `settings` table are now Fernet-encrypted
  at rest with the same key (`data/.encryption_key`) used elsewhere
  (#35, #165). Affected keys: `snmp_trap_community`,
  `email_smtp_password`, `radius_secret`, `builtin_radius_secret`,
  `backup_sftp_password`, `radius_server_secret`,
  `radius_server_ldap_bind_password`, `webhook_secret`. Existing rows
  are migrated in-place on next startup (idempotent on already-wrapped
  values via `is_encrypted()`); empty values are left alone since
  empty encodes "not configured" downstream. `set_setting`,
  `set_settings`, and `get_setting`/`get_all_settings` wrap and
  unwrap at the DB boundary so all callers keep seeing cleartext (#175).
- Settings > Updates no longer sits on a stale "Last check: 18 days ago"
  when the periodic background release-check has been failing. The error
  is now persisted to the new `autoupdate_last_check_error` setting on
  every failure (and cleared on success), and the panel surfaces it
  inline in red ("Last check 12:34 — failed: ..."). Follow-up to #144,
  which made the *manual* `Check now` button return errors but left
  the periodic check silently swallowing them so the panel never
  reflected them (#164).
- Config-push rollout `advance` and `resume` now revalidate the loaded
  `templates_snapshot` against the same `ping_watchdog` safety floor
  introduced in #167. A rollout started *before* that PR landed (with
  the old 15-minute `Watchdog Standard`) could otherwise still be
  advanced after the deploy because the snapshot is replayed verbatim
  and never went back through `validate_ping_watchdog_safety`.
  `_load_rollout_templates` now raises `ValueError` on any unsafe
  fragment; the two endpoints return HTTP 400 ("Cannot
  advance/resume — rollout snapshot is unsafe") and resume also flips
  the rollout to `paused` so the operator notices. Defense-in-depth:
  `_run_config_push_phase` revalidates the *merged* per-device config
  before the device's own dry-run, catching the edge case where two
  individually-safe templates `deep_merge` into an unsafe combo
  (e.g. one sets `enabled=true`, another lowers `failure`).
- `config_templates.config_fragment` is now Fernet-encrypted at rest with
  the same key (`data/.encryption_key`) used for device passwords
  (#35) and device-config snapshots. Templates carry SNMP RW
  communities, RADIUS service passwords, and `$1$<salt>$<hash>` device-
  user password hashes; previously these sat in plaintext in SQLite,
  so anyone with read access to the DB file or a CSV/SFTP backup could
  lift them. Existing rows are migrated in-place on next startup
  (idempotent — checks the Fernet `gAAAAA` prefix); the public
  `db.get_config_template*` and `db.save/update_config_template`
  helpers handle the wrap and unwrap, so callers see cleartext as
  before (#165).
- Config templates that enable `ping_watchdog` with a reboot trigger
  shorter than 30 minutes are now rejected by the template-save and
  config-push paths. The previously-seeded `Watchdog Standard` default
  of `interval=300, failure=3, addresses=[8.8.8.8, 1.1.1.1]` rebooted
  every device on a bench in lockstep when a brief upstream blip made
  both public IPs unreachable for 15 minutes (issue #162). The template
  form default for "Failures" is now `6` (30-min trigger). Operators
  can still use any combination of `interval` and `failure` that
  clears the 1800-second floor.
- Device portal: rebuilt the cert-untrusted fallback as a single
  "Sign in" button that opens a small popup, POSTs the login form into
  it (top-level navigation, which Firefox honours per the existing
  per-origin cert exception), then closes the popup as soon as the
  user does — or after 5s — and redirects the main window onto the
  device's now-logged-in home. Replaces the previous two-button
  cert-accept-then-poll flow that left Firefox users stuck because
  Firefox doesn't extend a manually-accepted self-signed cert
  exception to cross-origin subresource requests (the favicon probe
  and iframe login POST added in #110 both stayed silently blocked).
  Chrome's fast path is unchanged: when the probe succeeds, the
  iframe POST + redirect runs with no popup at all.
- Auto-update scheduler no longer spawns duplicate no-op rollouts when the
  per-tick eligibility check disagrees with the per-phase assignment check
  (cooldown days defaulted to `0` in the dedup path while the assignment
  step applied the configured cooldown). Both paths now use the same
  cooldown value, and `db.create_rollout` refuses to insert a second
  rollout for the same firmware set within 60s as a belt-and-suspenders
  guard. In our dev environment this bug had produced 265 identical rollouts
  for one firmware filename, created in clustered 3-minute bursts during
  Tue/Wed/Thu maintenance windows whenever CPE versions drifted relative
  to the AP.
- Users-template compliance check incorrectly flagged every fleet as non-compliant immediately after a successful push. Each push generates a fresh random salt for `$1$<salt>$<hash>` MD5-crypt values, so the template-side hash and the device-side hash encoded the same plaintext but never compared equal as strings — `fragment_matches`'s naïve string-equal returned False forever. Now the `system.users` path is special-cased: per-user comparison is keyed on `username` (not list index, since devices return users in factory order), and the `password` field tolerates differing hashes when both sides are valid 34-char `$1$<salt>$<hash>` strings. Plaintext or empty `password` on either side still falls back to exact-match — that's how factory-default credentials and post-reset states surface as drift, which is the actual goal of the Users compliance check
- Config-push rollouts no longer require a final "Advance" click after the pct100 phase finishes with no failures. `_run_config_push_phase` checks for any remaining `pending` devices across all phases at the end of each phase; if none are left and no failures occurred, the rollout transitions straight to `completed`. The post-pct100 `(Tap to finish)` step on the phase pill bar is gone for the happy path. Failures still pause for manual `Resume` as before
- Dashboard `failure_count` chip kept showing yesterday's resolved failure indefinitely. `get_enforce_failures` now suppresses any failed row that has a subsequent successful enforce row for the same IP — operators already saw the resolution in the log; pinning the failure to the chip just adds noise. Tie-breaks on `(enforced_at, id)` so rapid successive rows with identical 1-second-resolution timestamps are still ordered correctly. Failed rows stay in `config_enforce_log` for diagnostics; we just stop counting them as live drift once a success lands
- Users-category `config_templates` rows stored device-user passwords as **plaintext** in `config_fragment.system.users[*].password` and the matching `form_data.users[*].password`. SQL dumps, CSV backups, and anyone with `config_templates` read access could read the credentials directly — a soft-secret leak we should never have shipped. Plaintext is now hashed in place to `$1$<salt>$<hash>` MD5-crypt (the same format the device stores) at template-save time, and a one-shot startup migration (`_migrate_users_template_password_hashing`) re-hashes any pre-existing plaintext rows once on first boot of an upgraded build. The GET response also scrubs the stored hash and flags affected users with `has_stored_password: true` so the form can render a `(unchanged — leave blank)` placeholder instead of echoing even the hashed value to the browser. Operator UX: leaving the password field blank preserves the prior hash; typing a new value re-hashes; and the existing `_normalize_user_passwords` push-time hashing keeps the door closed even if a stray plaintext slips past
- "Update Available" banner in System > Updates rendered the "Update Now" button as faint white text on a near-invisible faded grey background. `.updates-banner-btn` only set `background` and `color`; with the global `* { padding:0; margin:0 }` reset removing browser defaults, the button kept the user-agent default border + grey gradient fill, and the green background never showed through. Filled in the missing `border`, `padding`, `font-size`, `font-weight`, and `border-radius` plus explicit `:hover` / `:active` / `:disabled` states. Same banner's release-notes bullets had wrap text flush left under the marker instead of indented under the previous line's text — `.release-notes-content ul` had `list-style: disc` but no `padding-left`, so default `list-style-position: outside` markers landed in the parent's left edge. Added `padding-left: 1.5em` and per-`li` line-height
- Auto-enforce was failing the canary push every day at 4 AM whenever the Users template was enforced, with `Configuration validation failed: Length of value for system.users.0.password_hash must be between 34 and 34 characters`. The Tachyon write validator only knows the JSON key `password` — `password_hash` is silently dropped as an unknown property. Within `password`, the validator accepts plaintext OR a 34-char `$1$<salt>$<hash>` MD5-crypt string for *existing* users, but for new users (when a Users template merge expands the user list) it strictly requires the 34-char hash. Manager auto-enforce had been sending plaintext, which works for the device's existing users but fails the moment the merge adds one. The Tachyon vendor client (`apply_config`) now hashes any plaintext `system.users[*].password` value through `passlib.hash.md5_crypt` before sending; values that already start with `$1$` (re-pushed configs, hand-pasted `openssl passwd -1` output) pass through untouched. Verified live against tw35-ap-test that the previously-rejected merged payload now passes the dry-run cleanly. New `passlib>=1.7.4` requirement (small pure-Python dep — `crypt` was deprecated in 3.12 and removed in 3.13)
- Job History "By Device" and "By Job" tabs displayed timestamps off by the operator's TZ offset. The manager container runs in UTC and writes `device_update_history.completed_at` / `job_history.completed_at` via `datetime.now().isoformat()`, which produces a naive ISO string with no `Z` suffix. The frontend's `new Date(naiveStr).toLocaleString()` then parses those strings as the *browser's* local time, so a UTC 21:21 event displayed as "9:21 PM" in a CDT browser instead of the correct "4:21 PM". Both views now normalize through a new `parseTimestampToDate(s)` helper that appends `Z` when no TZ marker is present, so `.toLocaleString()` converts to the operator's wall clock correctly. `loadAppUpdateStatus` was already doing this inline; the helper centralizes the pattern for future timestamp displays
- Config-push rollout phase pills (Canary / 10% / 50% / 100%) stayed visible in the Config tab status bar after a rollout finished, so a fully-green bar lingered until the next rollout started or the page reloaded — looking like the live status of whatever the operator did next (e.g. Check Compliance). The render function only cleared pills for `cancelled` rollouts; `completed` rollouts fell through and rendered four green dots indefinitely. Now the bar only shows pills while a rollout is `active` or `paused`; the toast on completion remains the success indicator
- Config tab "Auto-Enforce" toggle didn't visually flip when the operator confirmed enabling it. The PUT to `/api/settings` succeeded and the server-side state changed, but the toggle's `active` CSS class was never added — so the toggle stayed visually off until the next `loadEnforceStatus` run. Now the toggle flips immediately on click (matching every other toggle in the file, e.g. `toggleAppAutoUpdate`) and rolls back if the PUT fails
- TNS-100 switches showed an "update available" arrow on the Updates tab even when both firmware banks already ran the selected target version. Tachyon switch firmware filenames use a bare `tns-` prefix (e.g. `tns-1.12.8-r54729-...-tns-100-...bin`) where APs use `tna-30x-` / `tna-303l-`. The version-extraction regex in `_extract_version_from_filename` only knew the AP-style prefixes and the explicit `tns-100-` form, so it missed the actual filename, fell through to a fallback that captured only `1.12.8` (no `-r54729` build revision), and `_compare_versions` then saw the device's `1.12.8.54729` as *ahead* of target `1.12.8`. With `allow_downgrade=true` (the new default in PR #92), `_device_version_status` interpreted "ahead" as "needs an update" and lit the up-arrow. Added `tns` to the regex alternates and made the fallback capture the `-rN` revision when present, so future unrecognised filenames don't silently lose their build numbers either. Also keeps the duplicate copy in `scheduler.py` in sync (parameterized tests cover both).
- Config-push rollouts of 1–3 devices got stuck after canary because `_compute_phase_batch_size` allocates a per-phase floor of 1 device and the canary always consumes the first slot, leaving `pct10`/`pct50`/`pct100` with zero assigned devices. The advance endpoint's "at least one device succeeded" guard then 400-ed on every advance attempt past the first empty phase, with no path to completion short of cancelling the rollout. Advance now treats empty phases as auto-skippable (the safety guard only fires when the current phase actually has assigned devices) and walks past consecutive empty phases in a single call so a 1-device rollout completes with one click instead of being stranded at `pct10`. Discovered while smoke-testing PR #87 against a single-AP target on the dev instance
- AP poll cycle was destroying CPE per-poll outcome columns every minute. The pattern was `db.clear_cpes_for_ap(ip)` followed by `db.upsert_cpe(...)` — the DELETE removed every row, and the subsequent INSERT brought the row back with NULL `last_config_poll_at/status/error` because `upsert_cpe`'s column list (correctly) doesn't include those. Replaced with upsert-then-prune: a new `prune_stale_cpes(ap_ip, current_ips)` deletes only the CPE rows whose IPs are no longer attached to the AP, preserving outcome columns for CPEs that are still there. This was the actual reason the dev CPE outcome columns kept reverting to NULL even after PRs #81 and #83 shipped
- Config-poll exceptions raised by `client.connect()` (network unreachable, ECONNREFUSED, SSL handshake failure, timeout) used to bypass every per-device status write — the outer `except Exception` in `_fetch_and_store_config` only logged the error at debug level. Operators saw an indefinite gap that looked indistinguishable from "config unchanged". Now the outer except records `last_config_poll_status='unknown'` with the exception message so the failure has a visible reason. This is what was hiding the polling state of the 3 dev CPEs that were silently throwing connect errors after PR #52 shipped
- Per-device config-poll outcome (PR #52) now also tracked for CPEs. `cpe_cache` gains `last_config_poll_at`, `last_config_poll_status`, `last_config_poll_error` columns; `update_device_config_poll_status()` writes both `devices` and `cpe_cache` so the existing AP/switch/CPE shared poll path records an outcome regardless of role. Previously CPE config polling was fire-and-forget — a successful no-op (config unchanged, hash-matches) and a silent failure looked identical, hiding genuine polling problems behind unchanged `device_configs.fetched_at` timestamps. Now operators get the same `ok`/`timeout`/`http_status`/`json_decode`/`auth`/`unknown` taxonomy on CPEs as on APs and switches
- Daily config-poll catch-up now fires after a manager upgrade from a build that predated the `last_config_poll_at` persistence (PR #67). Previously, hydration found no setting, treated the manager like a fresh install, and silently waited until the next 04:00 — even when cached configs were days stale. Hydration now falls back to `MAX(fetched_at)` from `device_configs` when the setting is missing, with separator-aware UTC/local parsing and a clamp against future-dated rows. Real fresh installs (no setting AND no rows) keep the previous behavior
- Self-update now detects uncommitted local changes to tracked files in the manager repo *before* attempting `git checkout` and returns a structured `{success: false, dirty_tree: true, dirty_files: [...], suggested_command}` response instead of the opaque "Your local changes would be overwritten by checkout" error. Untracked files are not flagged because they don't block checkout. Operators get a clear message and a copy-pasteable `git stash` command instead of having to read the raw git error
- OIDC user roles edited in the Local Users table reverted to the `oidc_default_role` (or `viewer`) on the user's next login. Now the IdP is the source of truth only when an `admin_group` is configured; with no `admin_group`, manual UI changes persist across logins. The Local Users table also disables the role dropdown for OIDC users when an `admin_group` is configured (with a tooltip explaining the role is IdP-managed), and shows a toast confirmation when a role/enable change is saved
- Config tab summary chips ("0 Devices / Compliant / Non-Compliant / Unchecked") stayed at zero on initial page load when the WebSocket topology arrived after `loadConfigData()`; `updateUI()` now re-runs `updateConfigStats()` whenever topology updates so the chips reflect the live fleet
- Signal vs Distance chart silently swallowed CPEs that hadn't been polled yet — the `-100` fallback fell below the `-75` y-axis minimum, hiding the dot. CPEs without signal data now floor at `-88` and the y-axis extends to `-90` so Critical-tier and unpolled CPEs are visible; tooltip distinguishes "Signal: not yet polled" from real readings (also switched to `??` so a real `0` reading isn't dropped)
- "Update Available" banner in Settings > Updates stayed hidden even when an update was detected (inline `display:none` overrode the `.hidden` class toggle)
- Switch → AP topology cascade wasn't populating because `TachyonDriver` didn't expose `get_bridge_table()`; added passthrough so bridge entries are stored and APs render under their upstream switch
- Tachyon config GET/POST hit the wrong endpoint (`/cgi.lua/apiv1/config`) and returned HTTP 401 "Authorization Failed"; corrected to `/cgi.lua/config` so config backup, compliance, and push all work
- Signal vs Distance chart was empty whenever every AP at a site sat behind a managed switch — `updateChart()` only walked `site.aps[]` and missed `site.switches[].aps[]`; now iterates both, and selecting a switch in the topology scopes the chart to its nested APs
- Topology index (`rebuildTopologyIndex`) skipped APs and CPEs nested under managed switches, so `findAP`/`findCPE` returned null for those rows — broke "Edit notes", AP/CPE checkbox selection, and chart point highlight for switch-nested devices
- Site-wide iterators (Config tab badge, model/firmware filter dropdowns, "X Devices / Y Compliant" bar, site/all checkbox toggles + indeterminate state, CPE preservation across polls) walked only `site.aps[]` and undercounted or skipped switch-nested APs/CPEs; now traverse both branches via a shared `walkSiteAPs` helper, so site-row checkboxes also toggle every nested device row
- "Update site" firmware action and the config-push paths (rollout target builder, preview device picker — which also had a `site.access_points` typo — and "Push to selected") missed APs and CPEs nested under managed switches; switch-nested devices now flash with their site, count toward the confirmation summary, and resolve correctly for config push. "Push to selected" now drops unknown IPs with a toast instead of silently sending them as `type: 'ap'`
- Config-push rollout `all_aps` scope was sending `{type: 'site', id}` per site, which the backend resolves to APs + CPEs + switches — so picking "all APs" silently pushed to CPEs and switches too. The rollout target builder now enumerates per role for `all_aps`/`all_switches`/`all_cpes` (matching the existing pattern for the unassigned-site bucket) and only uses the site shortcut for `all` scope
- Crashed scheduled jobs no longer leave the rollout stuck "active" — `_finalize_crashed_job` was passing `learned_version=` instead of `learned_versions=`, so the scheduler call raised `TypeError` and the rollout never progressed
- Per-device window cutoff was off-by-one: at exactly `end_hour` the deferral fell into the overnight branch and computed ~24 hours remaining, so devices kept updating past the window
- Freeze windows configured with a date-only `end_date` (e.g., "2026-05-05") now cover the entire end-day inclusively; previously the lexical string compare excluded the entire end-day
- Scheduler now recovers orphaned active rollouts after a restart: pending devices whose update job died with the previous process are flipped to `deferred` so they retry next window instead of being silently skipped
- `_ran_today` startup recovery uses the configured timezone for the date key, preventing a same-day double-run when the container's system TZ differs from the configured TZ
- `trigger_canary_now` no longer raises `ValueError` when settings like `parallel_updates` or `min_temperature_c` are malformed; uses the safe `_as_int` / `_as_float` helpers
- Time-source drift validation samples the system clock after the external HTTP response so request latency cannot register as drift
- Stale job-completion events post-restart are now logged and reconciled if the active rollout still tracks the job_id, instead of silent drop
- Pre-rollback safety snapshot is now mandatory: if `/api/config-push/rollback/{ip}` can't capture the current config (device unreachable for fetch, empty response), the rollback is refused with HTTP 409 instead of proceeding silently. Operators can override with `force=true` in the request body, which logs a warning and writes a `config.rollback.force` audit-log entry. The response now includes `safety_snapshot_saved`, and the UI re-prompts the operator before forcing
- Deleting a device now also purges its rows in `config_enforce_log`, `device_update_history`, and `device_uptime_events`. Previously these audit/history tables accumulated orphaned rows keyed by stale IPs, and reusing an IP for a different device blended the histories. New `scripts/cleanup_orphaned_device_data.py` (with `--dry-run`) cleans up rows that orphaned before this fix shipped. `device_configs` is intentionally still soft-deleted via the recycle bin
- Daily config-poll window catch-up: the last successful poll time is now persisted to `settings.last_config_poll_at`, and on the next poll tick the manager checks whether that timestamp is older than 25h. If so it runs a catch-up poll instead of silently skipping the day. Previously the in-memory `_last_config_poll` was lost on restart, so a manager that was down during the configured poll hour would miss an entire day of compliance data with no signal to the operator
- Per-device config-poll outcome is now persisted to `devices.last_config_poll_at/_status/_error` (status one of `ok`, `timeout`, `http_status`, `json_decode`, `auth`, `unknown`). Previously a failed `get_config()` returned `None`, the device disappeared from `device_configs`, and the operator had no signal that polling was broken on a specific device. Tachyon driver now exposes `fetch_config()` that returns `(config, status, error)` for granular classification
- Signal vs Distance chart rendered fully blank (no axes, grid, or threshold lines) when every CPE in scope had a null `link_distance` — Chart.js v4's auto-scale collapsed the x-axis to a degenerate `[0, 0]` range, throwing in the user-supplied tick callback before the render could complete. The x-axis now anchors at `min: 0` with `suggestedMax: 100` and the tick callback guards non-numeric values; `initChart` is wrapped in try/catch so future Chart.js construction failures surface in the console instead of silently blanking the canvas

### Security
- **App updates are now signature-verified.** Every manager release from v1.4.0
  onward is a signed release, and the manager **refuses to install an update that
  isn't from us** — closing the path where a tampered release could push code to
  the host. Existing releases stay installable, so rollback still works and no
  deployment is left stranded. (See `docs/self-update-signing.md`.)

### Removed
- Settings > Backup & Restore "Remote Backups (SFTP)" list-and-restore panel hidden until the feature is finished. The placeholder "DANGEROUS" badge and "Loading backups…" spinner were the only thing visible to operators on instances without an SFTP server configured. The Run Now / Open SFTP Setup buttons remain so configuration still works; the JS (`loadRemoteBackups`, `restoreRemoteBackup`) is left in place so reviving the panel is a one-line markup change
- Appliance build infrastructure (OVA/QCOW2 image generation, Packer configs, build-appliance workflow)

## 1.3.0 - 2026-04-08

### Added
- Release validation for automated API-level smoke testing against live deployments
- "Dangerous" feature classification: 6 features that make sweeping network/auth changes are labeled with amber badges in the UI (config backup/restore, config templates, config compliance, config push, RADIUS, SSO/OIDC)
- `/api/features` endpoint returning feature map with enabled/dangerous status
- About panel in Settings (replaces License panel) showing version, instance ID, and GitHub link
- Config auto-enforce: automatically detect config drift and push corrections in phases (canary → 10% → 50% → 100%)
- Site-scoped config templates: site templates override global per category
- Config enforce log: audit trail of all auto-enforcement actions
- Syslog and Watchdog config template categories (replacing Discovery)
- Config push confirmation dialog and "All Switches" scope option
- SLA/uptime tracking with automatic state transition detection in poller
- Per-device and fleet-wide availability percentage calculations
- Uptime API endpoints: /api/uptime/device, /api/uptime/fleet, /api/uptime/events
- Device notes field for APs and switches
- Bulk device operations: enable, disable, delete, move to site
- OpenAPI documentation with tagged endpoints, Swagger UI at /docs, ReDoc at /redoc
- Bandwidth throttling for firmware uploads (configurable KB/s limit per device)
- Update analytics dashboard with summary stats, daily trends, model breakdown, error analysis, and device reliability
- SNMP trap notifications for firmware update job completion (SNMPv2c)
- SNMP trap configuration UI in Settings > Notifications panel
- Test trap button for verifying SNMP configuration
- Inline release notes display in Settings > Updates panel
- GitHub release notes categorization via `.github/release.yml`
- SHA256 integrity verification for firmware files before device upload
- Overall update timeout safety net (30 min APs/CPEs, 45 min switches)
- Concurrency limit (10) for RADIUS rollout device pushes
- Self-update safety gate: block app updates while firmware jobs are running
- Device offline/recovered email notifications
- RADIUS open client mode (accept any device with correct secret, default)
- HTTPS/SSL tab in App Settings
- Setup wizard replaced with App Settings auto-open on first run
- Weather temperature display on startup (no longer waits for first scheduler tick)

### Changed
- **Open-source conversion**: all features are now free and unlocked with no license key required
- Removed all billing/licensing infrastructure (license server, Stripe, activation, validation, grace periods, device counting, free-tier limits, nag banners)
- `updater/license.py` replaced by `updater/features.py`; `license.py` is now a thin re-export shim
- `require_feature()` and `require_pro()` are no-ops (kept in endpoint signatures for minimal diff)
- Repo references updated from `isolson/firmware-updater` to `sixtyops/manager`
- Docker image updated from `ghcr.io/isolson/firmware-updater` to `ghcr.io/sixtyops/manager`
- Website pricing section replaced with open-source feature list
- Privacy policy updated to remove license validation references
- Config push rollout controls (advance, resume, cancel) now require admin or operator role
- Complete rebrand from Tachyon to SixtyOps across codebase, Docker, appliance, and CI
- App Settings modal uses fixed height to prevent layout jumping between tabs
- Email notification subjects changed from `[Tachyon]` to `[SixtyOps]`
- Simplified to single-branch (`main`) workflow — no more `dev` staging branch

### Removed
- License key activation, deactivation, and validation endpoints
- License validator background task and grace period logic
- Free-tier device limits and nag banner
- `SIXTYOPS_FORCE_PRO` environment variable
- `website/billing.html`
- Stripe and billing references throughout codebase
- In-app subscription checkout with Stripe and auto-activation via instance_id
- Contextual license status banners (cancelled, over limit, expired, grace period)

### Fixed
- Crashed update jobs now properly clear active job state
- Website deploy pipeline (AWS OIDC credentials + S3/CloudFront)
- Logo alignment (icon sits on text baseline)
- Local Users tab not loading on initial Auth tab open
- Border radius normalization (5px → 6px)
- Appliance now boots on both Proxmox (virtio) and ESXi (SCSI) hypervisors via UUID-based fstab/bootloader and SCSI initramfs drivers
- Appliance SSL cert generation failure now stops the service instead of silently continuing
- Appliance boot disk detection is now automatic instead of hardcoded to /dev/vda
- Proxmox installation instructions corrected to use virtio disk controller

## 1.1.1-dev1 - 2026-02-19

### Added
- Release workflow protections (dev/stable split, manual approval for stable)
- Development documentation (CLAUDE.md, contributing section)
- System update overlay with progress tracking
- Settings notification dot for available updates

### Changed
- Updates panel layout and label clarity improvements

## 1.1.0 - 2026-02-19

### Added
- SSO/OIDC authentication save fix
- Updates panel layout improvements

## 1.0.5 - 2026-02-18

### Fixed
- Data directory permissions for Docker volumes

## 1.0.0 - 2026-02-17

### Added
- Gradual rollout for scheduled updates: canary (1 AP) -> 10% -> 50% -> 100%
- Rollout status card in Auto-Update tab with phase indicator and progress bar
- Rollout pause on failure with manual resume/cancel controls
- Target firmware version auto-detection after canary phase
- API endpoints: `GET /api/rollout/current`, `POST /api/rollout/{id}/resume`, `POST /api/rollout/{id}/cancel`
- `rollouts` and `rollout_devices` database tables
- CPE authentication probing - detects CPEs with OK/failed auth status
- Login retries for failed device connections
- System time validation against NTP sources before running updates
- Rebranded UI titles to "Unofficial Tachyon Networks Bulk Updater"
- CSV backup/restore for device lists
- Real-time status broadcasts
- Pre-rollout predictions
- Single-page monitor with settings drawer
- Firmware fetcher and UI polish

### Changed
- Device-level phase ordering replaces AP-group concurrency model
- Updates run in phases: CPEs pass 1 -> APs pass 1 -> APs pass 2 -> CPEs pass 2
- Split single Firmware tab into separate Firmware (file management) and Update (manual) tabs
- IP addresses in UI are now clickable links

### Security
- RADIUS authentication with local username/password fallback
- Session-based auth with 24-hour TTL and HTTPOnly cookies
- Resource cleanup and security hardening
- API security hardening

### Infrastructure
- Dockerfile and docker-compose.yml with persistent volumes
- Docker Compose split into base + standalone overlay
- Background network poller discovering APs and CPEs every 60 seconds
- SQLite persistence for devices, sessions, settings, and job history
