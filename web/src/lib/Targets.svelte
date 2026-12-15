<script>
  import { api, time } from './api';
  let { catalog, refresh } = $props();
  let dialog,
    selection = $state(null),
    pending = $state(false),
    error = $state(''),
    downgrade = $state(false);
  function select(family, version) {
    selection = { vendor: family.vendor, family: family.family, version };
    error = '';
    downgrade = false;
    dialog.showModal();
  }
  async function save() {
    if (pending) return;
    pending = true;
    try {
      await api('firmware/targets', { ...selection, allow_downgrade: downgrade });
      dialog.close();
      refresh();
    } catch (e) {
      if (e.code === 'downgrade_requires_confirmation' && !downgrade) downgrade = true;
      else error = e.message;
    } finally {
      pending = false;
    }
  }
  async function check() {
    pending = true;
    error = '';
    try {
      await api('firmware/fetch', {});
      refresh();
    } catch (e) {
      error = e.message;
    } finally {
      pending = false;
    }
  }
</script>

<div class="between">
  <small>
    {catalog.last_checked_at ? 'Last checked ' + time(catalog.last_checked_at) : 'No firmware check yet'}
  </small>
  <button class="iris" disabled={pending} onclick={check}>
    {pending ? 'Checking…' : 'Check firmware'}
  </button>
</div>
{#if error && !selection}<p role="alert">{error}</p>{/if}
{#each [...new Set(catalog.families.map((f) => f.vendor))] as vendor}
  <section class="surface">
    <h2 class="inset">{vendor}</h2>
    {#each catalog.families.filter((f) => f.vendor === vendor) as f}
      <details>
        <summary class="between inset">
          <span class="grow">{f.label || f.family}<small>{f.models.join(', ')}</small></span>
          <span class="right iris">
            {f.target?.version ?? 'No target'}<small>
              {!f.target ? 'View releases' : f.target.pinned ? 'Pinned' : 'Latest stable'} ▾
            </small>
          </span>
        </summary>
        {#if f.latest_stable}
          <button
            class="row item"
            disabled={pending || !f.target?.pinned}
            onclick={() => select(f, null)}
          >
            Follow latest stable · {f.latest_stable.version}
          </button>
        {/if}
        {#each f.releases as release}
          <button
            class="item between"
            disabled={pending ||
              !release.downloaded ||
              (f.target?.pinned && f.target.version === release.version)}
            onclick={() => select(f, release.version)}
          >
            <span>{release.version} · {release.channel}</span>
            <span>
              {!release.downloaded
                ? 'Not downloaded'
                : f.target?.pinned && f.target.version === release.version
                  ? 'Pinned'
                  : 'Pin version'}
            </span>
          </button>
        {:else}<p class="inset">No releases yet. Check firmware.</p>{/each}
      </details>
    {/each}
  </section>
{:else}<p>No vendor families are configured.</p>{/each}
<dialog
  bind:this={dialog}
  aria-labelledby="target-title"
  oncancel={(e) => {
    if (pending) e.preventDefault();
  }}
  onclose={() => {
    selection = null;
    error = '';
  }}
>
  {#if selection}
    <div class="stack">
      <h2 id="target-title">{downgrade ? 'Downgrade firmware?' : 'Change target version?'}</h2>
      <p>{selection.vendor} · {selection.family} → {selection.version ?? 'Latest stable'}</p>
      {#if downgrade}<p class="red">
          This is an older release. Downgrades can remove features or reset settings.
        </p>{/if}
      <p>This changes the scheduled target. It does not arm a rollout.</p>
      {#if error}<p role="alert">{error}</p>{/if}
      <div class="pair">
        <button disabled={pending} onclick={() => dialog.close()}>Cancel</button>
        <button class={downgrade ? 'danger' : 'action'} disabled={pending} onclick={save}>
          {downgrade ? 'Downgrade' : 'Save target'}
        </button>
      </div>
    </div>
  {/if}
</dialog>
