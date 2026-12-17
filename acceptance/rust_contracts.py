import os

import pytest


REQUIRED_TESTS = (
    "acceptance/test_multi_vendor_read.py::test_cambium_and_wave_discovery_poll_and_config_backup",
    "acceptance/test_console.py::test_rust_console_and_embedded_assets",
    "acceptance/test_standards_drift.py::test_standards_drift_auth_readback_filters_paging_and_secret_redaction",
    "acceptance/test_fake_tachyon.py::test_polls_fake_tachyon_online_with_firmware[one-ap]",
    "acceptance/test_fake_tachyon.py::test_polls_fake_tachyon_online_with_firmware[two-aps]",
    "acceptance/firmware/test_attempt.py::test_tachyon_single_bank_requires_approved_image_and_running_version",
    "acceptance/firmware/test_attempt.py::test_tachyon_rotates_pin_only_after_verified_firmware[verified]",
    "acceptance/firmware/test_attempt.py::test_tachyon_rotates_pin_only_after_verified_firmware[wrong-serial]",
    "acceptance/firmware/test_attempt.py::test_tachyon_rotates_pin_only_after_verified_firmware[wrong-version]",
    "acceptance/firmware/test_rollout.py::test_rollout_arms_once_snapshots_and_updates_cpe_before_ap",
    "acceptance/firmware/test_rollout.py::test_rollout_halts_on_failure_and_resume_retries_head_first",
    "acceptance/firmware/test_rollout.py::test_version_mismatch_releases_site_for_polling",
    "acceptance/firmware/test_rollout.py::test_global_stop_holds_rollout_without_writes_and_cancel_is_public",
    "acceptance/test_backup_config.py::test_tachyon_config_poll_creates_version_and_deduplicates",
    "acceptance/test_backup_config.py::test_rust_config_diff_is_scrubbed_and_device_scoped",
    "acceptance/test_backup_retention_alerts.py::test_backup_retention_prunes_oldest_versions",
    "acceptance/test_backup_retention_alerts.py::test_backup_scrubs_stored_password_but_diff_reports_change",
    "acceptance/test_backup_config.py::test_rust_daily_config_backup",
    "acceptance/test_snapshot_history.py::test_viewer_can_read_empty_snapshot_history",
    "acceptance/test_vendor_reads.py::test_tachyon_poll_faults",
    "acceptance/test_inventory.py::test_settings_read_and_write",
    "acceptance/test_settings.py::test_settings_survive_restart",
    "acceptance/test_settings.py::test_weather_status_requires_authentication_and_reports_missing_zip",
    "acceptance/test_settings.py::test_settings_can_return_to_auto_timezone",
    "acceptance/test_settings.py::test_invalid_scheduler_settings_reject_the_patch[unknown-time-zone]",
    "acceptance/test_settings.py::test_invalid_scheduler_settings_reject_the_patch[non-numeric-site-id]",
    "acceptance/test_settings.py::test_invalid_scheduler_settings_reject_the_patch[zero-site-id]",
    "acceptance/test_settings.py::test_invalid_scheduler_settings_reject_the_patch[out-of-range-site-id]",
    "acceptance/test_settings.py::test_invalid_scheduler_settings_reject_the_patch[site-ids-as-ap-addresses]",
    "acceptance/test_settings.py::test_invalid_scheduler_settings_reject_the_patch[invalid-ap-address]",
    "acceptance/test_settings.py::test_invalid_scheduler_settings_reject_the_patch[missing-ap-address]",
    "acceptance/test_settings.py::test_invalid_scheduler_settings_reject_the_patch[ap-addresses-as-site-ids]",
    "acceptance/test_settings.py::test_settings_webhook_stays_out_of_responses",
    "acceptance/test_health.py::test_health_checks_database_on_each_request",
    "acceptance/test_auth.py::test_first_run_setup",
    "acceptance/test_auth.py::test_concurrent_first_run_setup",
    "acceptance/test_auth.py::test_login_rejects_bad_password_and_authenticates_admin",
    "acceptance/test_auth.py::test_logout_revokes_the_session",
    "acceptance/test_auth.py::test_non_admin_can_sign_in_but_cannot_list_users[operator]",
    "acceptance/test_auth.py::test_non_admin_can_sign_in_but_cannot_list_users[viewer]",
    "acceptance/test_health.py::test_healthy",
    "acceptance/test_inventory.py::test_inventory_lists_redact_credentials",
    "acceptance/test_inventory.py::test_rust_inventory_roles_paging_and_atomic_writes",
    "acceptance/test_sites.py::test_site_crud",
    "acceptance/test_topology.py::test_topology_shape",
    "acceptance/test_ws.py::test_connect_sends_topology",
    "acceptance/test_ws.py::test_active_job_event",
    "acceptance/test_ws.py::test_connect_rejects_unauthenticated_client",
    "acceptance/test_ws.py::test_rust_topology_changes_reach_viewer_and_operator",
    "acceptance/test_ws.py::test_rust_ws_origin_and_logout",
    "acceptance/test_topology.py::test_rust_topology_links_cpes_to_their_site_ap",
    "acceptance/test_health.py::test_health_turns_degraded_when_database_is_unavailable",
    "acceptance/safety/test_recovery_key.py::test_verified_secret_survives_restart_and_exports_encrypted",
    "acceptance/safety/test_recovery_key.py::test_online_rotation_survives_restart",
    "acceptance/safety/test_recovery_key.py::test_backup_alone_cannot_recover_secrets",
    "acceptance/safety/test_recovery_key.py::test_restore_upload_limits",
    "acceptance/test_audit.py::test_settings_change_is_audited",
    "acceptance/test_audit.py::test_audit_log_requires_admin",
    "acceptance/safety/test_recovery_key.py::test_restore_activates_backup_and_drains_writers",
    "acceptance/safety/test_recovery_key.py::test_stalled_restore_body_releases_write_gate",
    "acceptance/safety/test_hardware_arming.py::test_hardware_key_register_arm_replay_and_revoke",
    "acceptance/safety/test_hardware_arming.py::test_hardware_key_required_on_a_new_install",
    "acceptance/safety/test_hardware_arming.py::test_policy_proof_and_passkey_grants",
    "acceptance/safety/test_config_compliance.py::test_config_compliance_public_run_path",
    "acceptance/safety/test_standards_scope.py::test_scope_inheritance",
    "acceptance/safety/test_standards_scope.py::test_ap_group_writes_require_admin_and_current_revision",
    "acceptance/safety/test_standards_scope.py::test_override_removal_and_same_scope_conflict",
    "acceptance/safety/test_classes_stages.py::test_unknown_change_class_has_no_apply_path",
    "acceptance/safety/test_classes_stages.py::test_preview_reports_gaps_and_blast_radius_without_writes",
    "acceptance/safety/test_executor_stop.py::test_config_writes_use_the_common_executor",
    "acceptance/safety/test_executor_stop.py::test_tachyon_ntp_write_uses_the_common_executor[verified]",
    "acceptance/safety/test_executor_stop.py::test_tachyon_ntp_write_uses_the_common_executor[collateral-change]",
    "acceptance/safety/test_executor_stop.py::test_tachyon_ntp_write_uses_the_common_executor[already-set]",
    "acceptance/safety/test_executor_stop.py::test_stop_survives_restart_and_audits_refused_writes",
    "acceptance/safety/test_executor_stop.py::test_stop_racing_admission",
    "acceptance/safety/test_executor_stop.py::test_admission_replay_and_stop_persist",
    "acceptance/safety/test_executor_stop.py::test_failure_hold_requires_admin_and_rejects_missing_id",
    "acceptance/safety/test_recovery_key.py::test_queue_lease_restart",
    "acceptance/safety/test_queue_windows.py::test_site_lease_honors_dst_and_cutoff",
    "acceptance/safety/test_executor_stop.py::test_executor_cancel_roles_and_restart",
    "acceptance/safety/test_executor_stop.py::test_executor_restore_discards_cancelled_and_queued_jobs",
    "acceptance/safety/test_executor_stop.py::test_disconnect_after_accepted_write",
    "acceptance/safety/test_executor_stop.py::test_recover_uncertain_write",
    "acceptance/safety/test_executor_stop.py::test_cancel_and_crash_require_readback_before_retry",
    "acceptance/safety/test_stop_in_flight.py::test_interrupted_config_write_recovers_while_stopped[release]",
    "acceptance/safety/test_stop_in_flight.py::test_interrupted_config_write_recovers_while_stopped[restart]",
    "acceptance/safety/test_stop_in_flight.py::test_two_device_stop_smoke[release]",
    "acceptance/safety/test_stop_in_flight.py::test_two_device_stop_smoke[restart]",
)


class ContractResults:
    def __init__(self):
        self.reports = {nodeid: {} for nodeid in REQUIRED_TESTS}

    def pytest_runtest_logreport(self, report):
        if report.nodeid in self.reports:
            phases = self.reports[report.nodeid]
            phases[report.when] = report.passed and not hasattr(report, "wasxfail")

    def missing_passes(self):
        return [
            nodeid for nodeid, phases in self.reports.items()
            if phases != {"setup": True, "call": True, "teardown": True}
        ]


def main():
    if os.environ.get("ACCEPTANCE_TARGET") != "rust":
        raise SystemExit("Set ACCEPTANCE_TARGET=rust for the Rust acceptance gate.")

    results = ContractResults()
    exit_code = pytest.main(["-v", *REQUIRED_TESTS], plugins=[results])
    missing = results.missing_passes()
    for nodeid in missing:
        print(f"Required Rust acceptance test did not pass: {nodeid}")
    return exit_code or (pytest.ExitCode.TESTS_FAILED if missing else pytest.ExitCode.OK)


if __name__ == "__main__":
    raise SystemExit(main())
