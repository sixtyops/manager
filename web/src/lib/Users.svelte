<script>
  import { api } from './api';
  import Load from './Load.svelte';
  import Confirm from './Confirm.svelte';
  let { user } = $props();
  const roles = ['viewer', 'operator', 'admin'];
  let username = $state(''),
    password = $state(''),
    role = $state('viewer'),
    error = $state(''),
    pending = $state(false),
    dialog;
  async function create(refresh) {
    if (pending) return;
    pending = true;
    error = '';
    try {
      await api('users', { username: username.trim(), password, role });
      username = '';
      role = 'viewer';
      refresh();
    } catch (e) {
      error = e.message;
    } finally {
      pending = false;
      password = '';
    }
  }
  function change(account, patch, label, refresh) {
    dialog.ask(
      label + '?',
      account.username + ' · ' + (patch.role || account.role),
      label,
      async () => {
        await api(`users/${account.id}`, patch, 'PATCH');
        refresh();
      },
      !!patch.disabled,
    );
  }
</script>

<Load load={() => api('users')} label="users">
  {#snippet children(data, refresh)}
    <form
      class="card stack"
      onsubmit={(e) => {
        e.preventDefault();
        create(refresh);
      }}
    >
      <label>Username<input required bind:value={username} autocomplete="off" /></label>
      <label>
        Initial password<input
          required
          type="password"
          autocomplete="new-password"
          bind:value={password}
        />
      </label>
      <label>
        Role<select bind:value={role}>
          {#each roles as name}<option>{name}</option>{/each}
        </select>
      </label>
      <button class="action" disabled={pending}>Create user</button>
      {#if error}<p role="alert">{error}</p>{/if}
    </form>
    <div class="surface">
      {#each data.users ?? data as account}
        {@const self = account.username === user.username}
        {@const disabled = account.disabled ?? !account.enabled}
        <div class="item between">
          <span class="grow">{account.username}<small>{disabled ? 'Disabled' : 'Active'}</small></span>
          <select
            class="fit"
            disabled={self}
            aria-label={'Role for ' + account.username}
            value={account.role}
            onchange={(e) => {
              const value = e.currentTarget.value;
              e.currentTarget.value = account.role;
              change(account, { role: value }, 'Change role', refresh);
            }}
          >
            {#each roles as name}<option value={name}>{name}</option>{/each}
          </select>
          <button
            disabled={self}
            class:red={!disabled}
            onclick={() =>
              change(
                account,
                { disabled: !disabled },
                disabled ? 'Enable user' : 'Disable user',
                refresh,
              )}
          >
            {disabled ? 'Enable' : 'Disable'}
          </button>
        </div>
      {/each}
    </div>
  {/snippet}
</Load>
<Confirm bind:this={dialog} />
