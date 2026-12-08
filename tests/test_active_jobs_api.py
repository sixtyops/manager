def test_active_jobs_lists_only_active_job_ids_and_status(authed_client, monkeypatch):
    from updater import app as app_module

    monkeypatch.setattr(app_module.db, "get_active_jobs", lambda: [
        {"job_id": "active-1", "status": "running", "device_ips_json": "[\"192.0.2.1\"]"},
    ])

    response = authed_client.get("/api/active-jobs")

    assert response.status_code == 200
    assert response.json() == {"jobs": [{"job_id": "active-1", "status": "running"}]}
