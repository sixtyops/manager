<script>
  import { api, time } from './api';
  import { register, proveKeyChange } from './arming';
  import Live from './Live.svelte';
  import Load from './Load.svelte';
  import Confirm from './Confirm.svelte';
  import Policy from './Policy.svelte';
  let { user } = $props();
  let name = $state(''),
    busy = $state(false),
    notice = $state(''),
    error = $state(''),
    dialog;
  async function enroll(refresh) {
    if (busy) return;
    busy = true;
    error = '';
    notice = 'Follow the browser instructions to register the new key.';
    try {
      const key = await register(user.username, name, (value) => (notice = value));
      name = '';
      notice = key.hardware_attested ? 'Hardware key registered.' : 'Passkey registered.';
      refresh();
    } catch (e) {
      notice = '';
      error = e.message;
    } finally {
      busy = false;
    }
  }
  function revoke(key, refresh) {
    dialog.ask(
      'Revoke key?',
      'Verify with an existing key to revoke ' + key.label + ' and its grants.',
      'Revoke key',
      async () => {
        const proof = await proveKeyChange({ operation: 'revoke', key_id: key.id });
        await api(`arming/keys/${key.id}`, proof, 'DELETE');
        notice = 'Key revoked.';
        refresh();
      },
      true,
    );
  }
</script>

<Load load={() => Promise.all([api('arming/keys'), api('settings')])} label="arming keys">
  {#snippet children([keys, settings], refresh)}
    {@const required = settings.settings['arming.require_hardware_key'] !== 'false'}
    {@const active = keys.filter((k) => !k.revoked_at)}
    <Policy {required} {refresh} />
    <form
      class="card stack"
      onsubmit={(e) => {
        e.preventDefault();
        enroll(refresh);
      }}
    >
      <label>Key name (optional)<input maxlength="60" bind:value={name} disabled={busy} /></label>
      {#if active.length}<small>Verify with an existing key after registering the new one.</small>{/if}
      <button class="action" disabled={busy}>
        {required ? 'Register hardware key' : 'Register key or passkey'}
      </button>
    </form>
    <div class="surface">
      {#each keys as key}
        <div class="item between">
          <span class="grow">
            {key.label} · {key.hardware_attested ? 'Hardware key' : 'Passkey'}
            <small>
              {key.revoked_at
                ? 'Revoked ' + time(key.revoked_at)
                : required && !key.hardware_attested
                  ? 'Blocked by policy'
                  : 'Registered ' + time(key.registered_at)}
            </small>
          </span>
          {#if !key.revoked_at}<button
              class="red"
              disabled={busy || active.length < 2}
              onclick={() => revoke(key, refresh)}
            >
              Revoke
            </button>{/if}
        </div>
      {:else}<p class="inset">Register a key before arming work.</p>{/each}
    </div>
    <h2>Active grants</h2>
    <Live load={() => api('arming/grants')} label="grants">
      {#snippet children(grants)}
        {#each grants as grant}
          <details class="card">
            <summary>Grant {grant.id} · Expires {time(grant.expires_at)}</summary>
            <p>{grant.window_key}</p>
            <small>Plan digest · {grant.plan_digest}</small>
          </details>
        {:else}<p>No active grants.</p>{/each}
      {/snippet}
    </Live>
  {/snippet}
</Load>
{#if notice}<p aria-live="polite">{notice}</p>{/if}
{#if error}<p role="alert">{error}</p>{/if}
<Confirm bind:this={dialog} />
