# Manager 2.0 disaster recovery

## Recovery targets

**Key points.** The proposed recovery time objective (RTO) is 120 minutes. The proposed recovery point objective (RPO) is 30 minutes. These targets remain proposed until the drill passes.

**Detail.** RTO starts at host loss and ends when operators have authenticated access, Manager has fresh polling, and safe control is ready. RPO measures the age of the newest complete, recoverable off-host snapshot at the time of loss.

## Scope

**Key points.** Rebuild Manager from an off-host backup on a clean host. Do not use warm standby or automatic failover.

**Detail.** This design applies to Manager 2.0 on a greenfield host. The host has no Manager 1.x database, so this design has no 1.x migration. It does not require OpenBao. It does not restore devices or authorize production deployment.

## Backup bundle

**Key points.** Every 15 minutes, a systemd timer must run the existing SQLite `VACUUM INTO` export, build a complete bundle, encrypt it, and send it with restic over SFTP to a dedicated repository on the Treehouse DR VPS. The operator provisions that repository.

**Detail.** The bundle contains the database snapshot with its wrapped keyring, firmware bytes referenced by Manager, Manager TOML and effective environment overrides, service, proxy, and TLS configuration, and a manifest. The manifest records the release digest, schema version, snapshot time, and hashes for every bundled file. Encrypt the whole bundle before upload. Exclude `keys/`, caches, and staging. Keep referenced firmware pinned until its upload completes.

Keep 48 hours of 15-minute copies and 30 daily copies. The source host must not be able to delete retained copies. Alert independently before snapshot age reaches 30 minutes. The backup path must not depend on Manager, SSO, or OpenBao to retrieve or decrypt a bundle.

The current export implementation creates a private SQLite snapshot with `VACUUM INTO`, syncs it, and records its export ID in SQLite. It does not bundle configuration or firmware, encrypt a whole-system bundle, or transfer data off-host. The proposed timer and transport are new work in [#1267](https://github.com/sixtyops/manager/issues/1267). See `rust/src/system_backup/mod.rs` lines 46-87.

## Offline escrow

**Key points.** The operator must hold recovery material offline and separate from the backups.

**Detail.** Escrow the recovery key, repository password and access, infrastructure credentials, and restored administrator login. None of these items may require Manager, SSO, or OpenBao to retrieve or decrypt backups. Do not place the recovery key directory in installation backups. The recovery implementation stores a service key outside the export directory; the backup contains ciphertext and the authenticated keyring. See `rust/src/recovery/README.md` lines 5-14.

## Restore procedure

**Key points.** Restore on a clean host with device egress blocked. Keep device writes stopped until the operator approves resume.

**Detail.**

1. Fence the old controller and its workers. Prevent the old host from reaching devices or accepting work.
2. Provision a clean host from the pinned Manager release. Restore service, proxy, and TLS configuration while device egress remains blocked.
3. Bootstrap a temporary local administrator. Use the escrowed repository access to retrieve a bundle. Verify its manifest and every file hash before use.
4. Upload the database snapshot and use Manager's existing restore validation and activation with the escrowed recovery key. Activation creates the service key slot. The existing restore path validates again before replacing live data and syncs the new key slot before commit. See `rust/src/recovery/README.md` lines 101-129 and `rust/src/recovery/activation.rs` lines 130-175.
5. Restore referenced firmware and verify its hashes. Sign in as the restored administrator.
6. Keep device writes stopped while Manager refreshes observations and reconciles interrupted operations. The restore clears last observations and last-seen times. It revokes sessions and clears jobs and leases. It does not import historical audit evidence; preserve that evidence in the archive. It also does not import safety holds, so the new host starts globally stopped and requires explicit operator review before resume.
7. The operator reviews recovery state and approves resume. Only then enable device writes.

The current Manager upload endpoint accepts at most 64 MiB, including the multipart envelope, and returns 408 when upload exceeds 60 seconds. At 2,000 devices with history, this can block recovery. Slice [#1265](https://github.com/sixtyops/manager/issues/1265) adds local-file restore. See `rust/src/recovery/README.md` lines 78-96.

## Controller and workers

**Key points.** The controller holds authoritative state. Workers are replaceable and use renewable leases.

**Detail.** A new controller epoch must reject stale workers. Slice [#1264](https://github.com/sixtyops/manager/issues/1264) adds stopped restore and fencing. Adding workers does not remove SQLite write contention. Measure contention at target scale; keep SQLite unless measurements require a change.

## Recovery drill

**Key points.** Run an isolated, non-production drill with 2,000 synthetic devices. The targets are met only when the drill passes.

**Detail.** Pass when recovery meets RTO of 120 minutes or less and RPO of 30 minutes or less; a wrong key or corrupt bundle leaves live state unchanged; stale workers cannot write; and device writes remain stopped until the operator approves resume. Slice [#1271](https://github.com/sixtyops/manager/issues/1271) provides drill fixtures and a runbook.

## Delivery slices

**Key points.** Deliver the design and implementation in dependency order.

**Detail.**

1. [#1263](https://github.com/sixtyops/manager/issues/1263): this design and README correction.
2. [#1264](https://github.com/sixtyops/manager/issues/1264): stopped restore and worker fencing.
3. [#1265](https://github.com/sixtyops/manager/issues/1265): local-file restore.
4. [#1267](https://github.com/sixtyops/manager/issues/1267): timer, export bundle, and transport.
5. [#1269](https://github.com/sixtyops/manager/issues/1269): retention and snapshot-age alert.
6. [#1271](https://github.com/sixtyops/manager/issues/1271): drill fixtures and runbook.
