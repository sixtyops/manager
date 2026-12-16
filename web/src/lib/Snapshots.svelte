<script>
  import { api, time } from './api';
  import { redactConfig, redactDiffLines } from './snapshots';
  import Load from './Load.svelte';
  let { device, viewer } = $props();
  let ip = $derived(encodeURIComponent(device.ip)),
    open = $state(false),
    a = $state(''),
    b = $state(''),
    busy = $state(false),
    notice = $state(''),
    error = $state('');
  async function backup() {
    if (busy) return;
    busy = true;
    error = '';
    notice = '';
    try {
      await api(`configs/${ip}/poll`, {}, 'POST', { 'Idempotency-Key': crypto.randomUUID() });
      notice = 'Backup requested. Refresh to check the result.';
    } catch (e) {
      error = e.message;
    } finally {
      busy = false;
    }
  }
</script>

<div class="between">
  <button class="iris" aria-expanded={open} onclick={() => (open = !open)}>View config</button>
  {#if !viewer}<button disabled={busy} onclick={backup}>Back up config</button>{/if}
</div>
{#if error}<p role="alert">{error}</p>{/if}
{#if notice}<p>{notice}</p>{/if}
{#if open}
  <Load load={() => api(`configs/${ip}`)} label="backup history">
    {#snippet children(data, refresh)}
      <button class="iris" onclick={refresh}>Refresh backups</button>
      {#if data.history.length}
        <Load load={() => api(`configs/${ip}/latest`)} label="latest config">
          {#snippet children(latest)}
            <details>
              <summary>Latest snapshot · {time(latest.captured_at)}</summary>
              <pre>{JSON.stringify(redactConfig(latest.config_json), null, 2)}</pre>
            </details>
          {/snippet}
        </Load>
        {#if data.history.length > 1}
          {#snippet options()}
            <option value="">Choose backup</option>{#each data.history as item}<option value={item.id}>
                {item.id} · {time(item.captured_at)}
              </option>{/each}
          {/snippet}
          <label>Compare<select bind:value={a}>{@render options()}</select></label>
          <label>With<select bind:value={b}>{@render options()}</select></label>
          {#if a && b && a !== b}
            <Load load={() => api(`configs/${ip}/diff?a=${a}&b=${b}`)} label="differences">
              {#snippet children(diff)}<pre>{redactDiffLines(diff.diff_lines).join('\n') ||
                    'No differences.'}</pre>{/snippet}
            </Load>
          {/if}
        {/if}
      {:else}<p>No backups yet.</p>{/if}
    {/snippet}
  </Load>
{/if}
