def test_topology_shape(admin_client):
    response = admin_client.get("/api/topology")
    assert response.status_code == 200
    data = response.json()
    assert isinstance(data["sites"], list)
    assert data["total_aps"] >= 0
    assert data["total_cpes"] >= 0
    assert data["total_switches"] >= 0
    assert set(data["overall_health"]) >= {"green", "yellow", "red"}
