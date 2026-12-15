<script>
  import Load from './Load.svelte';
  import { api, display, time } from './api';
  import Standards from './Standards.svelte';
  let { route, admin, stopped } = $props();
  let editing = $state(false);
  const levels = {
    global: 'Fleet',
    vendor: 'Vendor',
    model: 'Model',
    site: 'Site',
    ap_group: 'AP group',
    ap: 'AP',
    cpe: 'CPE',
  };
  let status = $state('all'),
    offset = $state(0),
    query = $state(''),
    selected = $state(null);
  let term = $derived(query.trim().toLowerCase());
  function matches(item) {
    return [
      item.ip,
      item.vendor,
      item.model,
      item.field,
      levels[item.source_level],
      display(item.expected),
      display(item.observed),
    ]
      .join(' ')
      .toLowerCase()
      .includes(term);
  }
  function load() {
    const filter = route === 'drift' ? 'drift' : status;
    return api('standards/drift?limit=100&status=' + filter + '&offset=' + offset);
  }
</script>

<div class="stack">
  {#if admin && editing}
    <Standards
      {levels}
      {stopped}
      close={() => {
        editing = false;
        selected = null;
      }}
    />
  {:else}
    {#if admin}<button class="action" onclick={() => (editing = true)}>
        Manage standards and fixes
      </button>{/if}
    {#if selected}
      {@const item = selected}
      <button class="iris" onclick={() => (selected = null)}>‹ All settings</button>
      <h2>{item.field} · {item.ip}</h2>
      <section class="card stack">
        <div class="between"><b>On device</b><span>{display(item.observed)}</span></div>
        <div class="between"><b>Expected</b><span>{display(item.expected)}</span></div>
        <small>{item.status} · Last capture {time(item.captured_at)}</small>
      </section>
      <Load load={() => api('standards?scope=device:' + item.device_id)} label="policy hierarchy">
        {#snippet children(view)}
          {@const source = view.source_level[item.field]}
          {#if source !== item.source_level || view.source_id[item.field] !== item.source_id || view.assignments[item.field]?.id !== item.assignment_id || view.revision[item.field] !== item.revision}
            <p role="alert">The standard changed. Return to the list and check the current value.</p>
          {:else}
            <div class="surface">
              {#each Object.entries(levels) as [id, label], i}
                <div class="row item" class:chosen={id === source}>
                  <span class="node">{i + 1}</span><span class="grow">{label}</span>
                  {#if id === source}<b>Effective · {view.source_id[item.field]}</b>{/if}
                </div>
              {/each}
            </div>
          {/if}
        {/snippet}
      </Load>
    {:else}
      {#if route !== 'drift'}
        <div class="choices between">
          {#each ['all', 'drift', 'unknown', 'compliant'] as name}
            <button
              aria-pressed={status === name}
              onclick={() => {
                status = name;
                offset = 0;
                query = '';
              }}
            >
              {name[0].toUpperCase() + name.slice(1)}
            </button>
          {/each}
        </div>
      {/if}
      <Load {load} label="managed settings">
        {#snippet children(data, refresh)}
          <div class="between">
            <small>
              {data.summary.drift} drift · {data.summary.unknown} unknown · {data.summary.compliant} compliant
            </small><button class="iris" onclick={refresh}>Refresh</button>
          </div>
          <input
            aria-label="Find a setting on this page"
            placeholder="Find a setting on this page"
            type="search"
            bind:value={query}
          />
          <div class="surface">
            {#each data.items.filter(matches) as item}
              <button class="item row" onclick={() => (selected = item)}>
                <span class="grow">
                  {item.field}<small>{item.ip} · {levels[item.source_level]}</small>
                </span>
                <span class="right" class:gold={item.status !== 'compliant'}>
                  {item.status}<small>{display(item.expected)} ›</small>
                </span>
              </button>
            {:else}<p class="inset">
                {data.items.length ? 'No matches. Clear the search.' : 'No settings in this view.'}
              </p>{/each}
          </div>
          {#if data.next_offset != null || offset}
            <div class="between">
              <button disabled={!offset} onclick={() => (offset -= 100)}>Previous</button><small>
                {offset + 1}–{offset + data.items.length} of {data.total}
              </small><button
                disabled={data.next_offset == null}
                onclick={() => (offset = data.next_offset)}
              >
                Next
              </button>
            </div>
          {/if}
        {/snippet}
      </Load>
    {/if}
  {/if}
</div>
