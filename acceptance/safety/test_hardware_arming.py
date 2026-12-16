import base64
import hashlib
import json
import sqlite3
import os
from datetime import datetime, timedelta, timezone

import pytest
from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat, load_pem_private_key
from cryptography import x509
from cryptography.x509.oid import NameOID
from acceptance.auth import complete_setup

from acceptance.auth import login
from acceptance.safety.arming import _register_key


def _b64(value):
    return base64.urlsafe_b64encode(value).rstrip(b"=").decode("ascii")


def _client_data(kind, challenge, origin):
    return _b64(json.dumps({"type": kind, "challenge": challenge, "origin": origin}, separators=(",", ":")).encode())


def _authenticator_data(origin, count, flags=0x05):
    rp_id = origin.split("://", 1)[1].split(":", 1)[0]
    return hashlib.sha256(rp_id.encode()).digest() + bytes([flags]) + count.to_bytes(4, "big")


def _cose_p256_key(public_key_sec1):
    assert len(public_key_sec1) == 65 and public_key_sec1[0] == 0x04
    return (
        bytes([0xA5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21, 0x58, 0x20])
        + public_key_sec1[1:33]
        + bytes([0x22, 0x58, 0x20])
        + public_key_sec1[33:65]
    )


def _registration_data(origin, credential_id, public_key_sec1, flags=0x45):
    rp_id = origin.split("://", 1)[1].split(":", 1)[0]
    return (
        hashlib.sha256(rp_id.encode()).digest()
        + bytes([flags])
        + (0).to_bytes(4, "big")
        + bytes(16)
        + len(credential_id).to_bytes(2, "big")
        + credential_id
        + _cose_p256_key(public_key_sec1)
    )


def _registration_signature(key, client, auth_data):
    return _b64(key.sign(auth_data + hashlib.sha256(client).digest(), ec.ECDSA(hashes.SHA256())))


def _assertion(key, origin, challenge, count, flags=0x05):
    client = json.dumps({"type": "webauthn.get", "challenge": challenge, "origin": origin}, separators=(",", ":")).encode()
    auth_data = _authenticator_data(origin, count, flags)
    signature = key.sign(auth_data + hashlib.sha256(client).digest(), ec.ECDSA(hashes.SHA256()))
    return {"client_data_json": _b64(client), "authenticator_data": _b64(auth_data), "signature": _b64(signature)}


_POLICY = "arming.require_hardware_key"
_KEYS = "/api/arming/keys"


def _passkey_registration(client, origin, key, credential):
    challenge = client.post(f"{_KEYS}/challenge").json()
    public_key = key.public_key().public_bytes(Encoding.X962, PublicFormat.UncompressedPoint)
    return {
        "challenge_id": challenge["id"],
        "credential_id": _b64(credential),
        "client_data_json": _client_data("webauthn.create", challenge["challenge"], origin),
        "authenticator_data": _b64(_registration_data(origin, credential, public_key, 0x4D)),
        "public_key_sec1": _b64(public_key),
        "attestation_format": "none",
        "label": "Test passkey",
    }


def _key_proof(challenge, key, credential, origin, count, flags=0x05):
    return dict(
        _assertion(key, origin, challenge["challenge"], count, flags),
        challenge_id=challenge["id"],
        credential_id=_b64(credential),
    )


@pytest.mark.known_bug(
    reason="Python does not have the Rust WebAuthn arming API.",
    issue="https://github.com/sixtyops/manager/issues/1497",
)
def test_allow_passkeys_on_a_new_install(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        assert client.get("/api/settings").json()["settings"][_POLICY] == "true"
        bootstrap = client.post(f"{_KEYS}/challenge").json()
        assert bootstrap["require_hardware_key"] is True
        assert bootstrap["active_key_count"] == 0
        key = ec.generate_private_key(ec.SECP256R1())
        registration = _passkey_registration(client, manager.url, key, b"new install")
        assert client.post(_KEYS, json=registration).status_code == 400

        assert client.put("/api/settings", json={_POLICY: "false"}).status_code == 200
        assert client.get("/api/settings").json()["settings"][_POLICY] == "false"
        bootstrap = client.post(f"{_KEYS}/challenge").json()
        assert bootstrap["require_hardware_key"] is False
        public_key = key.public_key().public_bytes(Encoding.X962, PublicFormat.UncompressedPoint)
        for flags in (0x4C, 0x49):
            data = _registration_data(manager.url, b"new install", public_key, flags)
            invalid = dict(registration, authenticator_data=_b64(data))
            assert client.post(_KEYS, json=invalid).status_code == 400
        response = client.post(_KEYS, json=registration)
        assert response.status_code == 200, response.text
        assert response.json()["hardware_attested"] is False


@pytest.mark.known_bug(
    reason="Python does not have the Rust WebAuthn arming API.",
    issue="https://github.com/sixtyops/manager/issues/1497",
)
def test_policy_proof_and_passkey_grants(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        origin = manager.url
        hardware = _register_key(client, origin)
        setting = {_POLICY: "false"}
        assert client.put("/api/settings", json=setting).status_code == 403
        assertion_path = f"{_KEYS}/assertion-challenge"
        enrollment = client.post(assertion_path, json={"operation": "enroll"}).json()
        proof = _key_proof(enrollment, hardware.private_key, hardware.credential_id, origin, 1)
        assert client.put("/api/settings", json=dict(setting, assertion=proof)).status_code == 403
        assert client.get("/api/settings").json()["settings"][_POLICY] == "true"

        policy = client.post(assertion_path, json={"operation": "allow_passkeys"}).json()
        proof = _key_proof(policy, hardware.private_key, hardware.credential_id, origin, 1)
        assert client.put("/api/settings", json=dict(setting, assertion=proof)).status_code == 200
        key = ec.generate_private_key(ec.SECP256R1())
        credential = b"synced passkey"
        registration = _passkey_registration(client, origin, key, credential)
        assert client.post(_KEYS, json=registration).status_code == 403
        assert client.post(_KEYS, json=dict(registration, assertion=proof)).status_code == 403
        enrollment = client.post(assertion_path, json={"operation": "enroll"}).json()
        enrollment_proof = _key_proof(enrollment, hardware.private_key, hardware.credential_id, origin, 2)
        response = client.post(_KEYS, json=dict(registration, assertion=enrollment_proof))
        assert response.status_code == 200, response.text
        assert [key["hardware_attested"] for key in client.get(_KEYS).json()] == [True, False]

        plan = {"plan_digest": "ab" * 32, "window_key": "passkey-window"}
        arm_path = "/api/arming/verify"
        grants = []
        for _ in range(2):
            staged = client.post("/api/arming/challenges", json=plan).json()
            assert _b64(credential) in staged["allow_credentials"]
            assertion = _key_proof(staged, key, credential, origin, 0, flags=0x1D)
            armed = client.post(arm_path, json=assertion)
            assert armed.status_code == 200, armed.text
            grants.append(armed.json()["id"])
            assert client.post(arm_path, json=assertion).status_code == 400

        stale = client.post("/api/arming/challenges", json=plan).json()
        assert client.put("/api/settings", json={_POLICY: "true"}).status_code == 200
        for grant in grants:
            assert client.get(f"/api/arming/grants/{grant}").json()["status"] == "revoked"
        assert client.put("/api/settings", json=dict(setting, assertion=proof)).status_code == 403
        staged = client.post("/api/arming/challenges", json=plan).json()
        assert staged["allow_credentials"] == [_b64(hardware.credential_id)]
        assert client.post(arm_path, json=_key_proof(stale, key, credential, origin, 0, flags=0x1D)).status_code == 400
        hardware_proof = _key_proof(staged, hardware.private_key, hardware.credential_id, origin, 3)
        assert client.post(arm_path, json=hardware_proof).status_code == 200
        with sqlite3.connect(manager.db_path) as database:
            actions = database.execute("SELECT action FROM audit_events WHERE target=? ORDER BY id", (_POLICY,))
            assert list(actions) == [("arming.passkeys_allowed",), ("arming.hardware_key_required",)]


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
        client_json = _client_data("webauthn.create", registration_challenge, origin)
        auth_data = _registration_data(origin, credential_id, public_key)
        root_key = load_pem_private_key(open(os.environ["ACCEPTANCE_ARMING_ROOT_KEY"], "rb").read(), password=None)
        root_cert = x509.load_pem_x509_certificate(open(os.environ["MANAGER_ARMING_ATTESTATION_ROOTS_PEM"], "rb").read())
        attestation_key = ec.generate_private_key(ec.SECP256R1())
        leaf_name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "Acceptance attestation")])
        leaf = (x509.CertificateBuilder().subject_name(leaf_name).issuer_name(root_cert.subject)
            .public_key(attestation_key.public_key()).serial_number(x509.random_serial_number())
            .not_valid_before(datetime.now(timezone.utc) - timedelta(minutes=1))
            .not_valid_after(datetime.now(timezone.utc) + timedelta(hours=1))
            .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
            .sign(root_key, hashes.SHA256()))
        attestation_signature = attestation_key.sign(auth_data + hashlib.sha256(base64.urlsafe_b64decode(client_json + "==")).digest(), ec.ECDSA(hashes.SHA256()))
        registration = {
            "challenge_id": challenge.json()["id"],
            "credential_id": _b64(credential_id),
            "public_key_sec1": _b64(public_key),
            "client_data_json": client_json,
            "authenticator_data": _b64(auth_data),
            "attestation_signature": _b64(attestation_signature),
            "attestation_x5c": [_b64(leaf.public_bytes(Encoding.DER))],
            "aaguid": "00000000-0000-0000-0000-000000000000",
            "attestation_format": "packed",
            "label": "Acceptance key",
        }
        missing_signature = dict(registration)
        missing_signature.pop("attestation_signature")
        assert client.post("/api/arming/keys", json=missing_signature).status_code in {400, 422}
        tampered_signature = dict(registration, attestation_signature=_b64(b"tampered"))
        assert client.post("/api/arming/keys", json=tampered_signature).status_code == 400
        software = ec.generate_private_key(ec.SECP256R1())
        software_cert = (x509.CertificateBuilder().subject_name(leaf_name).issuer_name(leaf_name)
            .public_key(software.public_key()).serial_number(x509.random_serial_number())
            .not_valid_before(datetime.now(timezone.utc) - timedelta(minutes=1))
            .not_valid_after(datetime.now(timezone.utc) + timedelta(hours=1))
            .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
            .sign(software, hashes.SHA256()))
        self_attested = dict(registration, attestation_x5c=[_b64(software_cert.public_bytes(Encoding.DER))])
        assert client.post("/api/arming/keys", json=self_attested).status_code in {400, 403}
        credential_leaf = (x509.CertificateBuilder().subject_name(leaf_name).issuer_name(root_cert.subject)
            .public_key(key.public_key()).serial_number(x509.random_serial_number())
            .not_valid_before(datetime.now(timezone.utc) - timedelta(minutes=1))
            .not_valid_after(datetime.now(timezone.utc) + timedelta(hours=1))
            .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
            .sign(root_key, hashes.SHA256()))
        same_key = dict(registration, attestation_x5c=[_b64(credential_leaf.public_bytes(Encoding.DER))],
            attestation_signature=_registration_signature(key, base64.urlsafe_b64decode(client_json + "=="), auth_data))
        assert client.post("/api/arming/keys", json=same_key).status_code == 400
        foreign_root_key = ec.generate_private_key(ec.SECP256R1())
        foreign_root_name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "Untrusted acceptance root")])
        foreign_leaf = (x509.CertificateBuilder().subject_name(leaf_name).issuer_name(foreign_root_name)
            .public_key(attestation_key.public_key()).serial_number(x509.random_serial_number())
            .not_valid_before(datetime.now(timezone.utc) - timedelta(minutes=1))
            .not_valid_after(datetime.now(timezone.utc) + timedelta(hours=1))
            .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
            .sign(foreign_root_key, hashes.SHA256()))
        untrusted = dict(registration, attestation_x5c=[_b64(foreign_leaf.public_bytes(Encoding.DER))])
        assert client.post("/api/arming/keys", json=untrusted).status_code == 400
        for flags in (0x44, 0x41, 0x05):
            invalid_flags = dict(registration, authenticator_data=_b64(_registration_data(origin, credential_id, public_key, flags)))
            assert client.post("/api/arming/keys", json=invalid_flags).status_code == 400
        substituted_key = ec.generate_private_key(ec.SECP256R1()).public_key().public_bytes(
            encoding=Encoding.X962,
            format=PublicFormat.UncompressedPoint,
        )
        mismatched_key = dict(registration, public_key_sec1=_b64(substituted_key))
        assert client.post("/api/arming/keys", json=mismatched_key).status_code == 400
        register = client.post("/api/arming/keys", json=registration)
        assert register.status_code == 200, register.text
        key_id = register.json()["id"]
        listed = client.get("/api/arming/keys")
        assert listed.status_code == 200
        assert listed.json()[0]["id"] == key_id
        assert "public_key_sec1" not in listed.json()[0]

        digest = hashlib.sha256(b"exact plan").hexdigest()
        staged = client.post("/api/arming/challenges", json={"plan_digest": digest, "window_key": "2026-12-11T12:00Z"})
        assert staged.status_code == 200, staged.text
        assert staged.json()["allow_credentials"] == [_b64(credential_id)]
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

        key_path = f"/api/arming/keys/{key_id}"
        assertion_path = "/api/arming/keys/assertion-challenge"
        last_key = client.post(assertion_path, json={"operation": "revoke", "key_id": key_id})
        assert last_key.status_code == 200, last_key.text
        last_proof = _assertion(key, origin, last_key.json()["challenge"], 2)
        last_proof.update(challenge_id=last_key.json()["id"], credential_id=_b64(credential_id))
        denied = client.request("DELETE", key_path, json=last_proof)
        assert denied.status_code == 409, denied.text
        assert "last active arming key" in denied.json()["detail"]
        assert client.get(f"/api/arming/grants/{grant_id}").json()["status"] == "active"

        second_key = ec.generate_private_key(ec.SECP256R1())
        second_credential = b"acceptance-second-yubikey"
        second_public_key = second_key.public_key().public_bytes(Encoding.X962, PublicFormat.UncompressedPoint)
        challenge = client.post("/api/arming/keys/challenge")
        assert challenge.status_code == 200, challenge.text
        second_client_data = _client_data("webauthn.create", challenge.json()["challenge"], origin)
        second_auth_data = _registration_data(origin, second_credential, second_public_key)
        second_registration = dict(
            registration,
            challenge_id=challenge.json()["id"],
            credential_id=_b64(second_credential),
            public_key_sec1=_b64(second_public_key),
            client_data_json=second_client_data,
            authenticator_data=_b64(second_auth_data),
            attestation_signature=_registration_signature(
                attestation_key, base64.urlsafe_b64decode(second_client_data + "=="), second_auth_data
            ),
        )
        denied = client.post("/api/arming/keys", json=second_registration)
        assert denied.status_code == 403, denied.text
        enroll = client.post(assertion_path, json={"operation": "enroll"})
        assert enroll.status_code == 200, enroll.text
        assert enroll.json()["allow_credentials"] == [_b64(credential_id)]
        enroll_proof = _assertion(key, origin, enroll.json()["challenge"], 2)
        enroll_proof.update(challenge_id=enroll.json()["id"], credential_id=_b64(credential_id))
        registered = client.post("/api/arming/keys", json=dict(second_registration, assertion=enroll_proof))
        assert registered.status_code == 200, registered.text

        assert client.delete(key_path).status_code == 403
        assert client.request("DELETE", key_path, json=enroll_proof).status_code == 403
        revoke = client.post(assertion_path, json={"operation": "revoke", "key_id": key_id})
        assert revoke.status_code == 200, revoke.text
        revoke_proof = _assertion(second_key, origin, revoke.json()["challenge"], 1)
        revoke_proof.update(challenge_id=revoke.json()["id"], credential_id=_b64(second_credential))
        revoked = client.request("DELETE", key_path, json=revoke_proof)
        assert revoked.status_code == 200, revoked.text
        assert client.get(f"/api/arming/grants/{grant_id}").json()["status"] == "revoked"

        staged_revoked = client.post("/api/arming/challenges", json={"plan_digest": digest, "window_key": "2026-12-11T14:00Z"})
        assert staged_revoked.status_code == 200, staged_revoked.text
        assert staged_revoked.json()["allow_credentials"] == [_b64(second_credential)]
        revoked_proof = _assertion(key, origin, staged_revoked.json()["challenge"], 3)
        revoked_proof.update(challenge_id=staged_revoked.json()["id"], credential_id=_b64(credential_id))
        assert client.post("/api/arming/verify", json=revoked_proof).status_code == 400

        second_key_id = registered.json()["id"]
        last_key = client.post(assertion_path, json={"operation": "revoke", "key_id": second_key_id})
        assert last_key.status_code == 200, last_key.text
        last_proof = _assertion(second_key, origin, last_key.json()["challenge"], 2)
        last_proof.update(challenge_id=last_key.json()["id"], credential_id=_b64(second_credential))
        denied = client.request("DELETE", f"/api/arming/keys/{second_key_id}", json=last_proof)
        assert denied.status_code == 409, denied.text
