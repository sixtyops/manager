<script>
  import { api } from './api';
  import Confirm from './Confirm.svelte';
  import Load from './Load.svelte';
  let { compact = false, children: ready } = $props();
  let generated = $state(''),
    password = $state(''),
    error = $state(''),
    pending = $state(false),
    backup = $state(null),
    dialog;
  async function perform(task) {
    if (pending) return;
    pending = true;
    error = '';
    try {
      await task();
    } catch (e) {
      error = e.message;
    } finally {
      pending = false;
    }
  }
  async function create(reset, refresh) {
    const result = await api('recovery/setup', { reset_unverified: reset });
    generated = result.recovery_key;
    password = '';
    refresh();
  }
  async function verify(refresh) {
    await api('recovery/verify', { recovery_key: password.trim() });
    generated = '';
    password = '';
    refresh();
  }
</script>

<Load load={() => api('recovery/status')} label="backup password">
  {#snippet children(data, refresh)}
    {#if data.status !== 'verified' || !compact}
      <section class="card stack">
        <h2>Backup password · {data.status}</h2>
        {#if data.status === 'verified'}
          <button
            class="action"
            disabled={pending}
            onclick={() =>
              perform(async () => {
                const value = await api('backups', {});
                backup = value.backup_id ?? value.id;
              })}
          >
            Create encrypted backup
          </button>
          {#if backup != null}<a
              href={'/api/backups/' + encodeURIComponent(backup) + '/download'}
              download
              data-sveltekit-reload
            >
              Download encrypted backup
            </a>{/if}
        {:else}
          <p>Save and verify your backup password to store radio credentials.</p>
          {#if generated}<p>Save this password now. Manager shows it only once.</p>
            <code id="recovery-key-value">{generated}</code>{/if}
          {#if data.status === 'unverified'}
            <form
              class="stack"
              onsubmit={(e) => {
                e.preventDefault();
                perform(() => verify(refresh));
              }}
            >
              <label>
                Paste backup password to confirm<input
                  required
                  type="password"
                  autocomplete="off"
                  bind:value={password}
                />
              </label>
              <button class="action" disabled={pending}>Verify backup password</button>
            </form>
            <button
              disabled={pending}
              onclick={() =>
                dialog.ask(
                  'Replace unverified password?',
                  'Discard the unverified password and generate a new one.',
                  'Replace password',
                  () => create(true, refresh),
                  true,
                )}
            >
              Create a new backup password
            </button>
          {:else}<button
              class="action"
              disabled={pending}
              onclick={() => perform(() => create(false, refresh))}
            >
              Create backup password
            </button>{/if}
        {/if}
        {#if error}<p role="alert">{error}</p>{/if}
      </section>
    {:else}
      {@render ready?.()}
    {/if}
  {/snippet}
</Load>
<Confirm bind:this={dialog} />
