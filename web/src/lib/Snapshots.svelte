<script>
  import { api, time } from './api';
  import {
    defaultComparePair,
    downloadUrl,
    redactConfig,
    redactDiffLines,
    shortHash,
  } from './snapshots';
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

{#if !viewer}
  <div class="between wrap">
    <button class="iris" aria-expanded={open} onclick={() => (open = !open)}>View config</button>
    <button disabled={busy} onclick={backup}>Back up config</button>
  </div>
{/if}
{#if error}<p role="alert">{error}</p>{/if}
{#if notice}<p>{notice}</p>{/if}
{#if open && !viewer}
  <Load load={() => api(`configs/${ip}`)} label="backup history">
    {#snippet children(data, refresh)}
      <div class="between wrap">
        <button class="iris" onclick={refresh}>Refresh backups</button>
        {#if data.history.length}
          <a class="iris" href={downloadUrl(device.ip)} download data-sveltekit-reload>
            Download latest config
          </a>
        {/if}
      </div>
      {#if data.history.length}
        {@const defaults = defaultComparePair(data.history)}
        {@const selectedA = a || defaults.a}
        {@const selectedB = b || defaults.b}
        <Load load={() => api(`configs/${ip}/latest`)} label="latest config">
          {#snippet children(latest)}
            <details>
              <summary>Latest snapshot · {time(latest.captured_at)}</summary>
              <pre>{JSON.stringify(redactConfig(latest.config_json), null, 2)}</pre>
            </details>
          {/snippet}
        </Load>
        <details>
          <summary>Backup history ({data.history.length})</summary>
          <div class="surface">
            {#each data.history as item (item.id)}
              <div class="item between wrap">
                <span>
                  {time(item.captured_at)}<small>#{item.id} · {shortHash(item.config_hash)}</small>
                </span>
                <a class="iris" href={downloadUrl(device.ip, item.id)} download data-sveltekit-reload>
                  Download
                </a>
              </div>
            {/each}
          </div>
        </details>
        {#if data.history.length > 1}
          {#snippet options()}
            <option value="">Choose backup</option>{#each data.history as item (item.id)}<option
                value={String(item.id)}
              >
                {item.id} · {time(item.captured_at)}
              </option>{/each}
          {/snippet}
          <div class="pair">
            <label>
              Compare<select value={selectedA} onchange={(e) => (a = e.currentTarget.value)}>
                {@render options()}
              </select>
            </label>
            <label>
              With<select value={selectedB} onchange={(e) => (b = e.currentTarget.value)}>
                {@render options()}
              </select>
            </label>
          </div>
          {#if selectedA && selectedB && selectedA !== selectedB}
            {#key selectedA + ':' + selectedB}
              <Load
                load={() => api(`configs/${ip}/diff?a=${selectedA}&b=${selectedB}`)}
                label="differences"
              >
                {#snippet children(diff)}<pre>{redactDiffLines(diff.diff_lines).join('\n') ||
                      'No differences.'}</pre>{/snippet}
              </Load>
            {/key}
          {/if}
        {/if}
      {:else}<p>No backups yet.</p>{/if}
    {/snippet}
  </Load>
{/if}
