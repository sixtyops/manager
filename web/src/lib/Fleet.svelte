<script>
  import VendorMark from './VendorMark.svelte';
  import Icon from './Icon.svelte';
  import Live from './Live.svelte';
  import Inventory from './Inventory.svelte';
  import Snapshots from './Snapshots.svelte';
  import Recovery from './Recovery.svelte';
  import Confirm from './Confirm.svelte';
  import ConfigJob from './ConfigJob.svelte';
  import { api, time, radioUrl } from './api';
  import { fleetRows, filterRows } from './fleet';
  let { route, admin, viewer, stopped } = $props();
  let editor = $state(),
    dialog,
    job = $state(null);
  let query = $state(''),
    filtersOpen = $state(false),
    selected = $state(null),
    filter = $state('All');
  let term = $derived(query.trim().toLowerCase());
  const offlineCpes = $derived(route === 'offline-cpes');
  const active = $derived(
    offlineCpes ? 'Offline CPEs' : route === 'alerts' ? 'Needs attention' : filter,
  );
  const filters = [
    ['All', '', 'All'],
    ['Needs attention', 'bell', 'Attention'],
    ['Offline', 'offline', 'Offline'],
    ['Needs trust', 'lock', 'Trust'],
    ['Out of date', 'firmware', 'Out of date'],
  ];

  async function load() {
    const [data, catalog] = await Promise.all([
      api('topology'),
      admin ? api('firmware/releases').catch(() => null) : null,
    ]);
    return {
      sites: data.sites,
      groups: data.sites.map((site) => ({ site, rows: fleetRows(site, catalog?.families) })),
      targetError: admin && !catalog,
    };
  }
  function confirmSite(...args) {
    editor.dismiss();
    dialog.ask(...args);
  }
</script>

{#snippet device(row, visibleIds)}
  {@const { d, parent, target, state, health } = row}
  {@const candidate = state === 'Out of date' ? target : null}
  {@const http = d.last_error === 'https_disabled'}
  {@const href = radioUrl(d.ip, http)}
  {@const canTrust = admin && d.pending_fingerprint && ['tls', 'ssh'].includes(d.pin_transport)}
  {@const linked = parent && visibleIds.has(parent.id)}
  <li class="radio" class:parent={d.role === 'ap'} class:child={linked}>
    <div class="address">
      <span class="health {health.icon}" role="img" title={health.label} aria-label={health.label}>
        <Icon name={health.icon} />
      </span>
      {#if href}
        <a {href} target="_blank" rel="noopener noreferrer">
          {http ? 'HTTP · ' : ''}{d.ip} <span aria-hidden="true">↗</span>
        </a>
      {:else}{d.ip}{/if}
      <span class="role">{d.role.toUpperCase()}</span>
      {#if linked}<span class="sr-only">AP {parent.ip}</span>{/if}
    </div>
    <div class="info">
      <span class="model"><VendorMark vendor={d.vendor} />{d.model || '—'}</span>
      <span class="firmware">
        <span class="version">
          <Icon name="versions" /><span class="sr-only">Firmware</span>{d.firmware_version || '—'}
          {#if candidate}
            <span
              class="candidate"
              role="img"
              aria-label={'Firmware candidate ' + candidate}
              title={'Firmware candidate ' + candidate}
            >
              <Icon name="arrow" />
            </span>
          {:else if state === 'On target'}
            <span class="current" role="img" aria-label="On target" title="On target">
              <Icon name="check" />
            </span>
          {/if}
        </span>
        {#if target && !candidate && state !== 'On target'}
          <small class="gold" title={state}><span class="sr-only">{state} </span>→ {target}</small>
        {:else if !target}
          <span class="sr-only">{state}</span>
        {/if}
      </span>
      <span class="signals">
        {#if parent && !linked && !offlineCpes}<small>
            AP {parent.ip}
          </small>{:else if d.role === 'cpe' && !parent}<small>Unlinked</small>{/if}
        {#if d.pending_fingerprint && !canTrust}<span class="badge">Trust pending</span>{/if}
        {#if d.last_error}<span class="badge">{d.last_error.replaceAll('_', ' ')}</span>{/if}
        {#if d.snmp_location_mismatch}<span class="badge">Site mismatch</span>{/if}
      </span>
      <button
        class="iris icon-button"
        title="Radio details"
        aria-label={'Details for ' + d.ip}
        onclick={() => editor.open('radio', { ...d, candidate })}
      >
        <Icon name="chev" tone="details" />
      </button>
    </div>
    {#if canTrust}
      <button
        class="action"
        aria-label={'Trust ' + d.pin_transport.toUpperCase() + ' pin for ' + d.ip}
        onclick={() => editor.trust(d)}
      >
        Trust
      </button>
    {/if}
    {#if http}<small class="gold warning">
        HTTP does not encrypt credentials. Enable HTTPS on the radio.
      </small>{/if}
  </li>
{/snippet}

<Live {load} label="sites">
  {#snippet children(data, refresh)}
    {@const site = data.sites.find((s) => s.id === selected)}
    {@const filterCount = Number(filter !== 'All') + Number(!!site)}
    {@const groups = data.groups
      .filter((g) => !site || g.site === site)
      .map((g) => ({ ...g, visible: filterRows(g.rows, active, term) }))
      .filter(
        (g) =>
          g.visible.length ||
          (!g.rows.length && active === 'All' && g.site.name.toLowerCase().includes(term)),
      )}
    <div class="stack fleet">
      {#if admin}<Recovery compact />{/if}
      <Inventory bind:this={editor} sites={data.sites} {refresh} {admin} {viewer}>
        {#snippet details(d)}
          <small>Last seen {time(d.last_seen_at ?? d.last_seen)}</small>
          {#if d.last_error}<span class="gold">{d.last_error.replaceAll('_', ' ')}</span>{/if}
          {#if d.snmp_location_mismatch}<span class="gold">
              Radio reports {d.observed_snmp_location}. Check the site assignment.
            </span>{/if}
          {#if !viewer && d.snmp_location_mismatch}
            <button
              class="iris"
              onclick={() =>
                confirmSite(
                  'Use reported site?',
                  d.observed_snmp_location,
                  'Use radio site',
                  async () => {
                    await api(`devices/${d.id}/sync-site-from-snmp`, {});
                    await refresh();
                  },
                )}
            >
              Use radio site
            </button>
            {#if admin}<button
                onclick={() =>
                  confirmSite(
                    'Stage location fix?',
                    d.ip + ' · Change the SNMP location to match the assigned site.',
                    'Stage fix',
                    async () => {
                      job = await api(`devices/${d.id}/snmp-location/stage`, {});
                    },
                  )}
              >
                Fix SNMP location
              </button>{/if}
          {/if}
          <Snapshots device={d} {viewer} />
        {/snippet}
      </Inventory>
      {#if job}
        <p>Set SNMP location to {job.target_location}</p>
        <ConfigJob {job} {stopped} />
      {/if}
      <div class="toolbar">
        <div class="search grow">
          <Icon name="search" />
          <input
            type="search"
            placeholder="Search"
            aria-label="Find a site or device"
            bind:value={query}
          />
        </div>
        {#if route === 'fleet' || data.sites.length}
          <button
            class="filter-toggle row iris"
            aria-expanded={filtersOpen}
            aria-controls="fleet-filters"
            onclick={() => (filtersOpen = !filtersOpen)}
          >
            <Icon name="filter" />Filters
            {#if filterCount}<span class="total">
                {filterCount}<span class="sr-only"> active</span>
              </span>{/if}
          </button>
        {/if}
        <button class="iris icon-button" aria-label="Refresh" title="Refresh" onclick={refresh}>
          <Icon name="refresh" />
        </button>
        {#if !viewer}
          <button
            class="iris icon-button"
            aria-label="Add site"
            title="Add site"
            onclick={() => editor.open('site')}
          >
            <Icon name="addSite" />
          </button>
          <button class="action row" aria-label="Add radio" onclick={() => editor.open('radio')}>
            <Icon name="add" />Radio
          </button>
        {/if}
      </div>
      {#if data.targetError}
        <div role="alert">
          Firmware targets unavailable. <button class="iris" onclick={refresh}>Retry</button>
        </div>
      {/if}
      <div id="fleet-filters" hidden={!filtersOpen}>
        {#if route === 'fleet'}
          <div class="chips wrap" role="group" aria-label="Device status">
            {#each filters as [name, icon, label]}
              <button
                aria-label={name}
                aria-pressed={filter === name}
                disabled={name === 'Out of date' && (!admin || data.targetError)}
                onclick={() => (filter = name)}
              >
                {#if icon}<Icon name={icon} />{/if}{label}
              </button>
            {/each}
          </div>
        {/if}
        {#if data.sites.length}
          <div class="chips sites" role="group" aria-label="Sites">
            <button aria-pressed={!site} onclick={() => (selected = null)}>All sites</button>
            {#each data.sites as s (s.id)}
              <button aria-pressed={site === s} onclick={() => (selected = site === s ? null : s.id)}>
                {s.name}
              </button>
            {/each}
          </div>
        {/if}
      </div>
      {#each groups as group (group.site.id)}
        {@const visibleIds = new Set(group.visible.map((row) => row.d.id))}
        <section class="surface">
          <div class="between site">
            <h2 class="row grow">
              <Icon name="site" />{group.site.name}<span class="total">
                {group.visible.length}<span class="sr-only">
                  {group.visible.length === 1 ? ' device' : ' devices'}
                </span>
              </span>
            </h2>
            {#if !viewer}
              <button
                class="iris icon-button"
                title="Edit site"
                aria-label={'Edit site ' + group.site.name}
                onclick={() => editor.open('site', group.site)}
              >
                <Icon name="edit" />
              </button>
              {#if !group.rows.length}<button
                  class="red icon-button"
                  aria-label={'Remove site ' + group.site.name}
                  title="Remove site"
                  onclick={() => editor.remove(group.site, true)}
                >
                  <Icon name="trash" />
                </button>{/if}
            {/if}
          </div>
          {#if group.visible.length}
            <ul>
              {#each group.visible as row (row.d.id)}{@render device(row, visibleIds)}{/each}
            </ul>
          {/if}
        </section>
      {:else}
        <p class="card">
          {offlineCpes
            ? 'No matching offline CPEs.'
            : route === 'alerts'
              ? 'No matching alerts.'
              : !data.sites.length
                ? 'No sites yet. Add a radio to start discovery.'
                : 'No matching radios.'}
        </p>
      {/each}
    </div>
  {/snippet}
</Live>
<Confirm bind:this={dialog} />

<style>
  .icon-button,
  .chips button,
  .model,
  .version,
  .current {
    display: flex;
    align-items: center;
    gap: 4px;
  }
  .icon-button {
    justify-content: center;
    width: 44px;
    flex: none;
  }
  .filter-toggle {
    gap: 4px;
    padding-inline: 6px;
    border-radius: 12px;
  }
  .filter-toggle[aria-expanded='true'] {
    background: var(--soft);
  }
  .chips + .chips {
    margin-top: 4px;
  }
  .toolbar .action {
    gap: 4px;
    padding-inline: 10px;
  }
  .search {
    position: relative;
  }
  .search :global(svg) {
    position: absolute;
    top: 12px;
    left: 10px;
    color: var(--muted);
    pointer-events: none;
  }
  .search input {
    padding-left: 36px;
  }
  .version :global(svg),
  .current :global(svg),
  .chips :global(svg) {
    width: 16px;
    height: 16px;
  }
  .version :global(svg),
  .site :global(h2 svg) {
    color: var(--muted);
  }
  .version .candidate :global(svg) {
    color: var(--orange);
    display: block;
    transform: rotate(-90deg);
    stroke-width: 2.6;
  }
  .current :global(svg) {
    color: var(--success-text);
  }
  .total {
    font-size: 13px;
    padding: 2px 8px;
    border-radius: 14px;
    background: var(--bg);
    color: var(--muted);
  }
  .fleet {
    isolation: isolate;
    gap: 8px;
  }
  .toolbar,
  .chips {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .chips {
    gap: 4px;
  }
  .chips button {
    justify-content: center;
    border-radius: 22px;
    padding: 5px 12px;
    font-size: 14px;
    background: var(--card-bg);
  }
  .chips [aria-pressed='true'] {
    background: var(--soft);
    color: var(--iris);
    box-shadow: inset 0 0 0 2px var(--iris);
  }
  .sites {
    overflow-x: auto;
  }
  .sites button {
    flex: none;
    max-width: 80%;
  }
  .surface {
    overflow: clip;
  }
  .site {
    position: sticky;
    top: calc(57px + env(safe-area-inset-top));
    z-index: 1;
    background: var(--card-bg);
    padding: 0 14px;
    min-height: 44px;
  }
  :global(header:has(.banner) + main) .site {
    top: calc(130px + env(safe-area-inset-top));
  }
  .site button {
    flex: none;
  }
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  .radio {
    --indent: 12px;
    position: relative;
    isolation: isolate;
    display: grid;
    grid-template-columns:
      minmax(225px, 1.35fr) minmax(0, 1fr) minmax(0, 1.2fr) minmax(0, 1fr)
      66px 44px;
    align-items: center;
    gap: 0 8px;
    border-top: 1px solid var(--line);
    padding: 5px 6px 5px var(--indent);
  }
  .parent {
    background: color-mix(in srgb, var(--soft) 55%, var(--card-bg));
  }
  .address {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-wrap: wrap;
  }
  .address a,
  .radio .action {
    position: relative;
    z-index: 1;
  }
  .address a {
    gap: 2px;
    font-size: 16px;
    font-weight: 650;
  }
  .address a span {
    font-size: 12px;
  }
  .role {
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.04em;
    color: var(--muted);
  }
  .parent .role {
    color: var(--ink);
  }
  .child .address {
    padding-left: 22px;
  }
  .child .address a {
    font-size: 14px;
    font-weight: 550;
  }
  .child::before,
  .child:has(+ .child)::after {
    content: '';
    position: absolute;
    top: -1px;
    left: calc(var(--indent) + 10px);
    height: 50%;
    width: 8px;
    border-left: 1px solid var(--border);
    border-bottom: 1px solid var(--border);
    border-bottom-left-radius: 6px;
  }
  .child:has(+ .child)::after {
    height: 100%;
    border-bottom: 0;
    border-radius: 0;
  }
  .health {
    display: flex;
    flex: none;
    color: var(--muted);
  }
  .health :global(svg) {
    width: 20px;
    height: 20px;
    stroke-width: 2.2;
  }
  .health.connected {
    color: var(--success-text);
  }
  .health.offline {
    color: var(--red);
  }
  .health.untrusted,
  .health.warning {
    color: var(--orange);
  }
  .info {
    display: contents;
  }
  .info button {
    grid-column: 6;
  }
  .info button::before {
    content: '';
    position: absolute;
    inset: 0;
  }
  .info button:hover:not(:disabled) {
    filter: none;
  }
  .radio:has(.info button:hover) {
    background: var(--soft);
  }
  .radio .action {
    grid-column: 5;
    grid-row: 1;
  }
  .model {
    font-size: 14px;
  }
  .model :global(svg) {
    width: 18px;
    height: 18px;
  }
  .firmware {
    color: var(--muted);
    font-size: 13px;
  }
  .signals {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 4px;
  }
  .badge {
    font-size: 12px;
    padding: 1px 5px;
    border-radius: 6px;
    background: var(--warning-bg);
    color: var(--warning-text);
  }
  small.warning {
    grid-column: 1/-1;
  }
  @media (max-width: 760px) {
    .fleet,
    .toolbar {
      gap: 4px;
    }
    .toolbar {
      margin-top: 6px;
      flex-wrap: wrap;
    }
    .toolbar .search {
      min-width: 100px;
    }
    .chips button {
      min-width: 44px;
      padding-inline: 6px;
      font-size: 13px;
    }
    .site {
      padding-inline: 10px 4px;
    }
    .radio {
      --indent: 10px;
      grid-template-columns: minmax(0, 1.2fr) minmax(0, 1fr) 50px 44px;
      gap: 0 4px;
      padding: 6px 2px 6px var(--indent);
    }
    .address {
      grid-area: 1/1/3/2;
      gap: 0 5px;
    }
    .model {
      grid-area: 1/2;
      font-size: 13px;
    }
    .firmware {
      grid-area: 2/2;
      font-size: 12px;
    }
    .radio:not(:has(.action)) :is(.model, .firmware) {
      grid-column-end: 4;
    }
    .signals {
      grid-area: 3/1/4/3;
      padding-left: 25px;
    }
    .child .signals {
      padding-left: 47px;
    }
    .child::before {
      height: 28px;
    }
    .info .iris {
      grid-area: 1/4/3/5;
    }
    .radio .action {
      grid-area: 1/3/3/4;
      font-size: 13px;
      padding-inline: 8px;
    }
    .version {
      gap: 2px;
    }
    .version :global(svg) {
      width: 14px;
      height: 14px;
    }
  }
  @media (max-width: 430px) {
    .filter-toggle {
      padding-inline: 2px;
    }
    .filter-toggle :global(svg) {
      display: none;
    }
    .chips.wrap button {
      flex: 1;
      padding-inline: 3px;
    }
    .chips.wrap :global(svg) {
      display: none;
    }
    .toolbar .action {
      padding-inline: 6px;
    }
    .address {
      gap: 0 4px;
    }
  }
</style>
