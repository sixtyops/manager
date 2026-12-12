import base64
import hashlib
import json
import sqlite3

import pytest
from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat
from acceptance.auth import complete_setup

from acceptance.auth import login


def _b64(value):
    return base64.urlsafe_b64encode(value).rstrip(b"=").decode("ascii")


def _client_data(kind, challenge, origin):
    return _b64(json.dumps({"type": kind, "challenge": challenge, "origin": origin}, separators=(",", ":")).encode())


def _authenticator_data(origin, count, flags=0x05):
    rp_id = origin.split("://", 1)[1].split(":", 1)[0]
    return hashlib.sha256(rp_id.encode()).digest() + bytes([flags]) + count.to_bytes(4, "big")


def _assertion(key, origin, challenge, count):
    client = json.dumps({"type": "webauthn.get", "challenge": challenge, "origin": origin}, separators=(",", ":")).encode()
    auth_data = _authenticator_data(origin, count)
    signature = key.sign(auth_data + hashlib.sha256(client).digest(), ec.ECDSA(hashes.SHA256()))
    return {"client_data_json": _b64(client), "authenticator_data": _b64(auth_data), "signature": _b64(signature)}


@pytest.mark.known_bug(
    reason="Python returns HTTP 404 from POST /api/arming/keys/challenge.",
    issue="https://github.com/sixtyops/manager/issues/1283",
)
def test_hardware_key_register_arm_replay_and_revoke(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        origin = manager.url
        key = ec.generate_private_key(ec.SECP256R1())
        credential_id = b"acceptance-yubikey-credential"

        challenge = client.post("/api/arming/keys/challenge")
        assert challenge.status_code == 200
        registration_challenge = challenge.json()["challenge"]
        public_key = key.public_key().public_bytes(
            encoding=Encoding.X962,
            format=PublicFormat.UncompressedPoint,
        )
        register = client.post("/api/arming/keys", json={
            "challenge_id": challenge.json()["id"],
            "credential_id": _b64(credential_id),
            "public_key_sec1": _b64(public_key),
            "client_data_json": _client_data("webauthn.create", registration_challenge, origin),
            "authenticator_data": _b64(_authenticator_data(origin, 0)),
            "label": "Acceptance key",
        })
        assert register.status_code == 200, register.text
        key_id = register.json()["id"]
        listed = client.get("/api/arming/keys")
        assert listed.status_code == 200
        assert listed.json()[0]["id"] == key_id
        assert "public_key_sec1" not in listed.json()[0]

        digest = hashlib.sha256(b"exact plan").hexdigest()
        staged = client.post("/api/arming/challenges", json={"plan_digest": digest, "window_key": "2026-12-11T12:00Z"})
        assert staged.status_code == 200, staged.text
        challenge_text = staged.json()["challenge"]
        proof = _assertion(key, origin, challenge_text, 1)
        proof.update(challenge_id=staged.json()["id"], credential_id=_b64(credential_id))
        armed = client.post("/api/arming/verify", json=proof)
        assert armed.status_code == 200, armed.text
        grant_id = armed.json()["id"]
        assert client.get(f"/api/arming/grants/{grant_id}").json()["status"] == "active"
        assert client.post("/api/arming/grants/consume", json={"plan_digest": hashlib.sha256(b"changed plan").hexdigest(), "window_key": "2026-12-11T12:00Z"}).status_code == 400
        assert client.post("/api/arming/verify", json=proof).status_code == 400

        expired = client.post("/api/arming/challenges", json={"plan_digest": digest, "window_key": "2026-12-11T11:00Z"})
        assert expired.status_code == 200
        with sqlite3.connect(manager.db_path) as database:
            database.execute("UPDATE arming_challenges SET expires_at=unixepoch()-1 WHERE id=?", (expired.json()["id"],))
        expired_proof = _assertion(key, origin, expired.json()["challenge"], 2)
        expired_proof.update(challenge_id=expired.json()["id"], credential_id=_b64(credential_id))
        assert client.post("/api/arming/verify", json=expired_proof).status_code == 400

        staged_bad = client.post("/api/arming/challenges", json={"plan_digest": digest, "window_key": "2026-12-11T13:00Z"})
        bad_proof = _assertion(key, origin, staged_bad.json()["challenge"], 2)
        bad_proof["signature"] = _b64(b"invalid-signature")
        bad_proof.update(challenge_id=staged_bad.json()["id"], credential_id=_b64(credential_id))
        assert client.post("/api/arming/verify", json=bad_proof).status_code == 400

        revoke = client.delete(f"/api/arming/keys/{key_id}")
        assert revoke.status_code == 200
        assert client.get(f"/api/arming/grants/{grant_id}").json()["status"] == "revoked"
        staged_revoked = client.post("/api/arming/challenges", json={"plan_digest": digest, "window_key": "2026-12-11T14:00Z"})
        revoked_proof = _assertion(key, origin, staged_revoked.json()["challenge"], 2)
        revoked_proof.update(challenge_id=staged_revoked.json()["id"], credential_id=_b64(credential_id))
        assert client.post("/api/arming/verify", json=revoked_proof).status_code == 400
