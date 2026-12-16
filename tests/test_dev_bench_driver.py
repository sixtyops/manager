import base64
import hashlib
import json

import pytest
from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import ec

from scripts.dev_bench_driver import BenchError, BenchKey, b64


def decode(value):
    return base64.urlsafe_b64decode(value + "=" * (-len(value) % 4))


def test_assertion_signs_the_server_challenge_and_rp_id():
    private = ec.generate_private_key(ec.SECP256R1())
    key = BenchKey(private)
    challenge = {"id": 17, "challenge": b64(bytes(range(32))), "allow_credentials": [b64(key.credential)]}
    origin = "https://manager.example:8443"
    assertion = key.assertion(challenge, origin, "manager.example")

    assert assertion["challenge_id"] == 17
    assert assertion["credential_id"] == challenge["allow_credentials"][0]
    assert all("=" not in assertion[field] for field in ("authenticator_data", "client_data_json", "signature"))
    auth = decode(assertion["authenticator_data"])
    assert auth == hashlib.sha256(b"manager.example").digest() + b"\x05\0\0\0\0"
    client = decode(assertion["client_data_json"])
    assert json.loads(client) == {
        "type": "webauthn.get", "challenge": challenge["challenge"], "origin": origin, "crossOrigin": False,
    }
    signature = decode(assertion["signature"])
    private.public_key().verify(signature, auth + hashlib.sha256(client).digest(), ec.ECDSA(hashes.SHA256()))
    tampered = client.replace(b":8443", b":9443")
    with pytest.raises(InvalidSignature):
        private.public_key().verify(signature, auth + hashlib.sha256(tampered).digest(), ec.ECDSA(hashes.SHA256()))


def test_assertion_refuses_a_challenge_that_excludes_its_key():
    key = BenchKey(ec.generate_private_key(ec.SECP256R1()))
    challenge = {"id": 17, "challenge": b64(bytes(32)), "allow_credentials": []}
    with pytest.raises(BenchError, match="did not allow this bench key"):
        key.assertion(challenge, "https://manager.example", "manager.example")
