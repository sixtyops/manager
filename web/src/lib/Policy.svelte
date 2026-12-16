<script>
  import { api } from './api';
  import { proveKeyChange } from './arming';
  import Confirm from './Confirm.svelte';
  let { required, refresh } = $props();
  let dialog;
  async function setPolicy(next) {
    const payload = { 'arming.require_hardware_key': String(next) };
    if (!next) {
      const keys = await api('arming/keys');
      if (keys.some((key) => !key.revoked_at))
        payload.assertion = await proveKeyChange({ operation: 'allow_passkeys' });
    }
    await api('settings', payload, 'PUT');
    refresh();
  }
  function change(e) {
    const next = e.currentTarget.checked;
    e.currentTarget.checked = required;
    dialog.ask(
      next ? 'Require hardware keys?' : 'Allow passkeys?',
      next
        ? 'Passkeys will stop working for arming. Manager revokes their grants. Make sure you have an eligible hardware key.'
        : 'Passkeys can arm fleet changes. If a key is registered, verify with an existing key to allow passkeys.',
      next ? 'Require hardware keys' : 'Allow passkeys',
      () => setPolicy(next),
      !next,
    );
  }
</script>

<section class="card stack">
  <label class="between">
    Require hardware key<input type="checkbox" checked={required} onchange={change} />
  </label>
  <small>
    {required
      ? 'Use an attested hardware key such as a YubiKey.'
      : 'Hardware keys and passkeys can arm work.'}
  </small>
</section>
<Confirm bind:this={dialog} />
