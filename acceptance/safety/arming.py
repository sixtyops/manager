"""Create test-only grants through the same WebAuthn API used by operators."""

import base64
import hashlib
import json
import os
import sqlite3
from dataclasses import dataclass
from datetime import date, datetime, timedelta, timezone
from urllib.parse import urlparse

from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography import x509
from cryptography.x509.oid import NameOID
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat


@dataclass
class _TestKey:
    private_key: ec.EllipticCurvePrivateKey
    credential_id: bytes
    sign_count: int = 0


_keys: dict[str, _TestKey] = {}


def _b64(value):
    return base64.urlsafe_b64encode(value).rstrip(b"=").decode("ascii")


def _client_data(kind, challenge, origin):
    return json.dumps(
        {"type": kind, "challenge": challenge, "origin": origin},
        separators=(",", ":"),
    ).encode()


def _cose_p256_key(public_key_sec1):
    assert len(public_key_sec1) == 65 and public_key_sec1[0] == 0x04
    return (
        bytes([0xA5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21, 0x58, 0x20])
        + public_key_sec1[1:33]
        + bytes([0x22, 0x58, 0x20])
        + public_key_sec1[33:65]
    )


def _authenticator_data(origin, flags, credential_id=None, count=0, public_key_sec1=None):
    rp_id = urlparse(origin).hostname
    data = hashlib.sha256(rp_id.encode()).digest() + bytes([flags]) + count.to_bytes(4, "big")
    if credential_id is not None:
        data += bytes(16) + len(credential_id).to_bytes(2, "big") + credential_id
        if public_key_sec1 is not None:
            data += _cose_p256_key(public_key_sec1)
    return data


def arm_job(client, database_path, job_id, window_key):
    """Arm the job's durable intent digest with the target's test key."""
    requested = date.fromisoformat(window_key)
    for offset in (-1, 0, 1):
        _arm_window(client, database_path, job_id, (requested + timedelta(days=offset)).isoformat())


def arm_firmware_attempt(client, plan_digest, window_key):
    """Arm one firmware attempt and window with the target's test key."""
    _arm_window(client, None, None, window_key, plan_digest_override=plan_digest)


def _register_key(client, origin):
    key = ec.generate_private_key(ec.SECP256R1())
    credential_id = os.urandom(32)
    challenge = client.post("/api/arming/keys/challenge")
    assert challenge.status_code == 200, (challenge.status_code, challenge.text)
    client_json = _client_data("webauthn.create", challenge.json()["challenge"], origin)
    public_key = key.public_key().public_bytes(Encoding.X962, PublicFormat.UncompressedPoint)
    auth_data = _authenticator_data(origin, 0x45, credential_id, public_key_sec1=public_key)
    root_key = serialization.load_pem_private_key(open(os.environ["ACCEPTANCE_ARMING_ROOT_KEY"], "rb").read(), password=None)
    attestation_key = ec.generate_private_key(ec.SECP256R1())
    root_cert = x509.load_pem_x509_certificate(open(os.environ["MANAGER_ARMING_ATTESTATION_ROOTS_PEM"], "rb").read())
    leaf_name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "Acceptance FIDO Attestation")])
    leaf = (x509.CertificateBuilder().subject_name(leaf_name).issuer_name(root_cert.subject)
        .public_key(attestation_key.public_key()).serial_number(x509.random_serial_number())
        .not_valid_before(datetime.now(timezone.utc) - timedelta(minutes=1))
        .not_valid_after(datetime.now(timezone.utc) + timedelta(hours=1))
        .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
        .sign(root_key, hashes.SHA256()))
    signature = attestation_key.sign(auth_data + hashlib.sha256(client_json).digest(), ec.ECDSA(hashes.SHA256()))
    registered = client.post("/api/arming/keys", json={
        "challenge_id": challenge.json()["id"],
        "credential_id": _b64(credential_id),
        "public_key_sec1": _b64(public_key),
        "client_data_json": _b64(client_json),
        "authenticator_data": _b64(auth_data),
        "signature": _b64(signature),
        "attestation_signature": _b64(signature),
        "attestation_x5c": [_b64(leaf.public_bytes(serialization.Encoding.DER))],
        "aaguid": "00000000-0000-0000-0000-000000000000",
        "attestation_format": "packed",
        "label": "Acceptance test key",
    })
    assert registered.status_code == 200, registered.text
    return _TestKey(key, credential_id)


def _arm_window(client, database_path, job_id, window_key, *, plan_digest_override=None):
    origin = str(client.base_url).rstrip("/")
    # The target keeps its database and fixture paths when it restarts.
    target_key_path = os.environ["ACCEPTANCE_ARMING_ROOT_KEY"]
    key = _keys.get(target_key_path)
    if key is None:
        key = _register_key(client, origin)
        _keys[target_key_path] = key

    if plan_digest_override is None:
        with sqlite3.connect(database_path) as database:
            plan_digest = database.execute(
                "SELECT lower(hex(intent_digest)) FROM config_job_admission WHERE job_id=?",
                (job_id,),
            ).fetchone()[0]
    else:
        plan_digest = plan_digest_override
    staged = client.post("/api/arming/challenges", json={
        "plan_digest": plan_digest,
        "window_key": window_key,
    })
    assert staged.status_code == 200, staged.text
    client_json = _client_data("webauthn.get", staged.json()["challenge"], origin)
    count = key.sign_count + 1
    auth_data = _authenticator_data(origin, 0x05, count=count)
    signature = key.private_key.sign(auth_data + hashlib.sha256(client_json).digest(), ec.ECDSA(hashes.SHA256()))
    armed = client.post("/api/arming/verify", json={
        "challenge_id": staged.json()["id"],
        "credential_id": _b64(key.credential_id),
        "client_data_json": _b64(client_json),
        "authenticator_data": _b64(auth_data),
        "signature": _b64(signature),
    })
    assert armed.status_code == 200, armed.text
    key.sign_count = count
