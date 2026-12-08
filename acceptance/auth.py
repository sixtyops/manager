def complete_setup(client, password):
    response = client.post("/setup", data={
        "new_password": password,
        "confirm_password": password,
    })
    assert response.status_code == 303
    assert response.headers["location"] == "/login"


def login(client, username, password):
    response = client.post("/login", data={"username": username, "password": password})
    assert response.status_code == 303
    assert response.headers["location"] == "/"
