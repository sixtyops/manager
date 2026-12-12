"""Create test-only grants through the same WebAuthn API used by operators."""

import base64
import hashlib
import json
import sqlite3
from datetime import date, timedelta
from urllib.parse import urlparse

from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat


def _b64(value):
    return base64.urlsafe_b64encode(value).rstrip(b"=").decode("ascii")


def _client_data(kind, challenge, origin):
    return json.dumps(
        {"type": kind, "challenge": challenge, "origin": origin},
        separators=(",", ":"),
    ).encode()


def _authenticator_data(origin, flags, credential_id=None, count=0):
    rp_id = urlparse(origin).hostname
    data = hashlib.sha256(rp_id.encode()).digest() + bytes([flags]) + count.to_bytes(4, "big")
    if credential_id is not None:
        data += bytes(16) + len(credential_id).to_bytes(2, "big") + credential_id
    return data


def arm_job(client, database_path, job_id, window_key):
    """Register a generated test key and arm the job's durable intent digest."""
    requested = date.fromisoformat(window_key)
    for offset in (-1, 0, 1):
        _arm_window(client, database_path, job_id, (requested + timedelta(days=offset)).isoformat())


def _arm_window(client, database_path, job_id, window_key):
    origin = str(client.base_url).rstrip("/")
    key = ec.generate_private_key(ec.SECP256R1())
    credential_id = hashlib.sha256(f"acceptance-key-{job_id}-{window_key}".encode()).digest()
    challenge = client.post("/api/arming/keys/challenge")
    assert challenge.status_code == 200, (challenge.status_code, challenge.text)
    client_json = _client_data("webauthn.create", challenge.json()["challenge"], origin)
    auth_data = _authenticator_data(origin, 0x45, credential_id)
    public_key = key.public_key().public_bytes(Encoding.X962, PublicFormat.UncompressedPoint)
    signature = key.sign(auth_data + hashlib.sha256(client_json).digest(), ec.ECDSA(hashes.SHA256()))
    registered = client.post("/api/arming/keys", json={
        "challenge_id": challenge.json()["id"],
        "credential_id": _b64(credential_id),
        "public_key_sec1": _b64(public_key),
        "client_data_json": _b64(client_json),
        "authenticator_data": _b64(auth_data),
        "signature": _b64(signature),
        "aaguid": "00000000-0000-0000-0000-000000000000",
        "attestation_format": "acceptance",
        "label": "Acceptance test key",
    })
    assert registered.status_code == 200, registered.text

    with sqlite3.connect(database_path) as database:
        plan_digest = database.execute(
            "SELECT lower(hex(intent_digest)) FROM config_job_admission WHERE job_id=?",
            (job_id,),
        ).fetchone()[0]
    staged = client.post("/api/arming/challenges", json={
        "plan_digest": plan_digest,
        "window_key": window_key,
    })
    assert staged.status_code == 200, staged.text
    client_json = _client_data("webauthn.get", staged.json()["challenge"], origin)
    auth_data = _authenticator_data(origin, 0x05, count=1)
    signature = key.sign(auth_data + hashlib.sha256(client_json).digest(), ec.ECDSA(hashes.SHA256()))
    armed = client.post("/api/arming/verify", json={
        "challenge_id": staged.json()["id"],
        "credential_id": _b64(credential_id),
        "client_data_json": _b64(client_json),
        "authenticator_data": _b64(auth_data),
        "signature": _b64(signature),
    })
    assert armed.status_code == 200, armed.text
