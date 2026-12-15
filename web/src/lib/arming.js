import { api } from './api';
function bytesToBase64(bytes) {
  let binary = '';
  for (const b of bytes) binary += String.fromCharCode(b);
  return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

function decode64(str) {
  return Uint8Array.from(atob(str.replace(/-/g, '+').replace(/_/g, '/')), (c) => c.charCodeAt(0));
}

function cbor(bytes) {
  let i = 0;
  function read() {
    const first = bytes[i++];
    const major = first >> 5;
    const ai = first & 31;
    let n;
    if (ai < 24) n = ai;
    else if (ai === 24) n = bytes[i++];
    else if (ai === 25) {
      n = (bytes[i] << 8) | bytes[i + 1];
      i += 2;
    } else if (ai === 26) {
      n = new DataView(bytes.buffer, bytes.byteOffset + i, 4).getUint32(0);
      i += 4;
    } else if (ai === 27) {
      n = new DataView(bytes.buffer, bytes.byteOffset + i, 8).getBigUint64(0);
      i += 8;
    } else throw Error('Unsupported CBOR length');
    if (major === 0) return n;
    if (major === 1) return -1 - n;
    if (major === 2) {
      const v = bytes.slice(i, i + n);
      i += n;
      return v;
    }
    if (major === 3) {
      const v = new TextDecoder().decode(bytes.slice(i, i + n));
      i += n;
      return v;
    }
    if (major === 4) {
      const a = [];
      for (let j = 0; j < n; j++) a.push(read());
      return a;
    }
    if (major === 5) {
      const m = new Map();
      for (let j = 0; j < n; j++) m.set(read(), read());
      return m;
    }
    if (major === 7 && ai === 20) return false;
    if (major === 7 && ai === 21) return true;
    if (major === 7 && ai === 22) return null;
    throw Error('Unsupported CBOR value');
  }
  return { value: read(), offset: i };
}

async function getArmingAssertion(challenge) {
  const allowCredentials = (challenge.allow_credentials || []).map((id) => ({
    type: 'public-key',
    id: decode64(id),
  }));
  if (!allowCredentials.length) throw Error('Register an eligible key under More → Arming keys first.');
  if (!navigator.credentials) throw Error('This browser does not support WebAuthn.');
  const assertion = await navigator.credentials.get({
    publicKey: {
      challenge: decode64(challenge.challenge),
      rpId: location.hostname,
      allowCredentials,
      userVerification: 'required',
      timeout: 60000,
    },
  });
  return {
    challenge_id: challenge.id,
    credential_id: bytesToBase64(new Uint8Array(assertion.rawId)),
    client_data_json: bytesToBase64(new Uint8Array(assertion.response.clientDataJSON)),
    authenticator_data: bytesToBase64(new Uint8Array(assertion.response.authenticatorData)),
    signature: bytesToBase64(new Uint8Array(assertion.response.signature)),
  };
}

export async function proveKeyChange(operation) {
  const challenge = await api('arming/keys/assertion-challenge', operation);
  return getArmingAssertion(challenge);
}

export async function armPlan({ plan_digest, window_key }) {
  if (!/^[a-f0-9]{64}$/.test(plan_digest) || !window_key)
    throw Error('Reload the plan to check its identity and window.');
  const challenge = await api('arming/challenges', { plan_digest, window_key });
  const proof = await getArmingAssertion(challenge);
  return api('arming/verify', proof);
}
export async function register(username, name, notify) {
  if (!navigator.credentials) throw Error('This browser does not support WebAuthn.');
  const challenge = await api('arming/keys/challenge', {});
  const required = challenge.require_hardware_key !== false;

  const label = name.trim() || (required ? 'YubiKey' : 'Passkey');
  const userId = new Uint8Array(8);
  new DataView(userId.buffer).setBigUint64(0, BigInt(challenge.id));
  const credential = await navigator.credentials.create({
    publicKey: {
      challenge: decode64(challenge.challenge),
      rp: { id: location.hostname, name: 'SixtyOps Manager' },
      user: { id: userId, name: username, displayName: username },
      pubKeyCredParams: [{ type: 'public-key', alg: -7 }],
      attestation: required ? 'direct' : 'none',
      authenticatorSelection: {
        ...(required ? { authenticatorAttachment: 'cross-platform' } : {}),
        residentKey: required ? 'discouraged' : 'preferred',
        userVerification: 'required',
      },
      timeout: 60000,
    },
  });
  const parsed = cbor(new Uint8Array(credential.response.attestationObject)).value;
  const authData = parsed.get('authData');
  const stmt = parsed.get('attStmt');
  const coseStart =
    55 + new DataView(authData.buffer, authData.byteOffset, authData.byteLength).getUint16(53);
  const keyMap = cbor(authData.slice(coseStart)).value;
  const x = keyMap.get(-2);
  const y = keyMap.get(-3);
  if (!(x instanceof Uint8Array) || !(y instanceof Uint8Array) || x.length !== 32 || y.length !== 32) {
    throw Error('Invalid P-256 public key');
  }
  const publicKey = new Uint8Array(65);
  publicKey[0] = 4;
  publicKey.set(x, 1);
  publicKey.set(y, 33);
  const x5c = stmt.get('x5c') || [];
  let assertion;
  if (challenge.active_key_count > 0) {
    notify('Verify with an existing arming key to finish registration.');
    assertion = await proveKeyChange({ operation: 'enroll' });
  }
  return api('arming/keys', {
    challenge_id: challenge.id,
    credential_id: bytesToBase64(new Uint8Array(credential.rawId)),
    public_key_sec1: bytesToBase64(publicKey),
    client_data_json: bytesToBase64(new Uint8Array(credential.response.clientDataJSON)),
    authenticator_data: bytesToBase64(authData),
    attestation_x5c: x5c.map(bytesToBase64),
    attestation_signature: bytesToBase64(stmt.get('sig') || new Uint8Array()),
    attestation_format: parsed.get('fmt'),
    label,
    assertion,
  });
}
