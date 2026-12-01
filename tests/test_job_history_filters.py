def test_job_history_filters_and_paginates_over_100_rows(authed_client, mock_db):
    mock_db.executemany(
        "INSERT INTO job_history "
        "(job_id, completed_at, success_count, failed_count, skipped_count, cancelled_count, "
        "devices_json, ap_cpe_map_json, device_roles_json) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        [
            (
                f"job-{i:03}",
                "2026-04-02T12:00:00" if i == 124 else "2026-04-01T12:00:00",
                0 if i == 124 else 1,
                1 if i == 124 else 0,
                0,
                0,
                "[]",
                "{}",
                "{}",
            )
            for i in range(125)
        ],
    )
    mock_db.commit()

    first = authed_client.get("/api/job-history?per_page=100")
    second = authed_client.get("/api/job-history?per_page=100&offset=100")
    filtered = authed_client.get(
        "/api/job-history?per_page=100&status=failed&from_date=2026-04-02&to_date=2026-04-02T23:59:59"
    )

    assert first.status_code == second.status_code == filtered.status_code == 200
    assert first.json()["total"] == 125
    assert len(first.json()["jobs"]) == 100
    assert len(second.json()["jobs"]) == 25
    assert filtered.json()["total"] == 1
    assert [job["job_id"] for job in filtered.json()["jobs"]] == ["job-124"]
