<script>
  import VendorMark from './VendorMark.svelte';
  import Icon from './Icon.svelte';
  import Live from './Live.svelte';
  import Inventory from './Inventory.svelte';
  import Snapshots from './Snapshots.svelte';
  import Recovery from './Recovery.svelte';
  import Confirm from './Confirm.svelte';
  import ConfigJob from './ConfigJob.svelte';
  import { api, time, radioUrl, go, VENDOR_LABEL } from './api';
  import Snooze from './Snooze.svelte';
  import { fleetRows, filterRows, snoozeLabel } from './fleet';
  import { fleetExportUrl } from './snapshots';
  let { route, admin, viewer, stopped } = $props();
  let editor = $state(),
    dialog,
    job = $state(null);
  let query = $state(''),
    filtersOpen = $state(false),
    selected = $state(null),
    filter = $state('All'),
    vendor = $state(null),
    role = $state(null);
  let term = $derived(query.trim().toLowerCase());
  const offlineCpes = $derived(route === 'offline-cpes');
  const active = $derived(
    offlineCpes
      ? 'Offline CPEs'
      : route === 'alerts'
        ? 'Needs attention'
        : route === 'missing-targets'
          ? 'No target'
          : filter,
  );
  const filters = [
    ['Needs attention', 'bell', 'Attention', 'Devices with warnings or no current connection'],
    ['Offline', 'offline', 'Offline', 'Offline devices'],
    ['Needs trust', 'lock', 'Trust', 'Devices awaiting fingerprint approval'],
    ['Out of date', 'firmware', 'Out of date', 'Devices below their firmware target'],
    ['No target', '', 'No target', 'Devices without a firmware target'],
    ['Snoozed', '', 'Snoozed', 'Devices or sites with updates snoozed'],
  ];
  const roles = [
    ['ap', 'AP'],
    ['cpe', 'CPE'],
    ['switch', 'Switch'],
    ['router', 'Router'],
  ];
  const vendorLabel = (v) => VENDOR_LABEL[v] || v;
  function clear() {
    filter = 'All';
    vendor = role = selected = null;
  }
  // Nonmodal: no backdrop or focus trap, so the header Global Stop stays reachable.
  function dismiss(node, close) {
    const toggle = node.parentElement.querySelector('.filter-toggle');
    const outside = (t) => !node.contains(t) && !toggle.contains(t);
    const down = (e) => !node.hidden && outside(e.target) && close();
    const key = (e) => {
      if (e.key !== 'Escape' || node.hidden) return;
      close();
      toggle.focus();
    };
    const out = (e) => !node.hidden && e.relatedTarget && outside(e.relatedTarget) && close();
    document.addEventListener('pointerdown', down);
    document.addEventListener('keydown', key);
    node.parentElement.addEventListener('focusout', out);
    return {
      destroy() {
        document.removeEventListener('pointerdown', down);
        document.removeEventListener('keydown', key);
        node.parentElement.removeEventListener('focusout', out);
      },
    };
  }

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

{#snippet device(row, visibleIds, refresh)}
  {@const { d, parent, family, target, state, firmware, health } = row}
  {@const candidate = state === 'Out of date' ? target : null}
  {@const http = d.last_error === 'https_disabled'}
  {@const href = radioUrl(d.ip, http)}
  {@const canTrust = admin && d.pending_fingerprint && ['tls', 'ssh'].includes(d.pin_transport)}
  {@const linked = parent && visibleIds.has(parent.id)}
  {@const details = 'details-' + d.id}
  {@const role =
    d.role === 'cpe'
      ? parent
        ? 'CPE linked to parent AP ' + parent.ip
        : 'CPE not linked to a parent AP'
      : d.role === 'ap'
        ? 'Access point'
        : d.role}
  <li
    title={d.role === 'cpe' ? role : undefined}
    class="radio"
    class:parent={d.role === 'ap'}
    class:child={linked}
  >
    <div class="identity">
      <div class="address">
        <label for={details}>
          <span class="health {health.icon}" role="img" title={health.title} aria-label={health.title}>
            <Icon name={health.icon} />
          </span>
        </label>
        {#if href}
          <a
            title={'Open ' + d.ip + (http ? ' over HTTP' : ' over HTTPS')}
            {href}
            target="_blank"
            rel="noopener noreferrer"
          >
            {http ? 'HTTP · ' : ''}{d.ip} <span aria-hidden="true">↗</span>
          </a>
        {:else}{d.ip}{/if}
        <label for={details}><span class="role" title={role}>{d.role.toUpperCase()}</span></label>
        {#if linked}<span class="sr-only">{role}</span>{/if}
      </div>
      <label for={details}><span class="hostname" title={d.hostname}>{d.hostname || ''}</span></label>
    </div>
    <div class="info">
      <label for={details}>
        <span class="model" title={d.model || 'Device model unavailable'}>
          <VendorMark vendor={d.vendor} />{d.model || '—'}
        </span>
      </label>
      {#snippet version()}
        <span class="version" title={firmware}>
          <Icon name="versions" /><span class="sr-only">Firmware</span>{d.firmware_version || '—'}
          {#if candidate}
            <span class="candidate" role="img" aria-label={firmware} title={firmware}>
              <Icon name="arrow" />
            </span>
          {:else if state === 'On target'}
            <span class="current" role="img" aria-label={firmware} title={firmware}>
              <Icon name="check" />
            </span>
          {/if}
        </span>
        {#if target && !candidate && state !== 'On target'}
          <small title={firmware}>{state === 'Above target' ? 'Ahead' : 'Target'} {target}</small>
        {:else if !target}
          {#if state === 'No target'}<small class="gold" title={firmware}>
              {family ? 'Set target' : 'No family'}
            </small>{:else}<span class="sr-only">{state}</span>{/if}
        {/if}
      {/snippet}
      {#if family?.family}
        <button
          class="firmware"
          title={firmware}
          onclick={() => go('versions/' + family.vendor + '/' + family.family)}
        >
          {@render version()}
          <span class="sr-only">Change target for {family.label}</span>
        </button>
      {:else}
        <label for={details}><span class="firmware" title={firmware}>{@render version()}</span></label>
      {/if}
      <label for={details}>
        <span class="signals">
          {#if parent && !linked && !offlineCpes}<small title={role}>
              AP {parent.ip}
            </small>{:else if d.role === 'cpe' && !parent}<small title={role}>Unlinked</small>{/if}
          {#if d.snooze_until}<span class="badge" title={snoozeLabel(d)}>Snoozed</span>{/if}
          {#if d.pending_fingerprint && !canTrust}<span class="badge" title={health.title}>
              Trust pending
            </span>{/if}
          {#if d.last_error}<span
              class="badge"
              title={'Device error: ' + d.last_error.replaceAll('_', ' ')}
            >
              {d.last_error.replaceAll('_', ' ')}
            </span>{/if}
          {#if d.snmp_location_mismatch}<span
              class="badge"
              title="SNMP location differs from assigned site"
            >
              Site mismatch
            </span>{/if}
        </span>
      </label>
      <button
        class="iris icon-button"
        id={details}
        title={'Details for ' + d.ip}
        aria-label={'Details for ' + d.ip}
        onclick={() => editor.open('radio', { ...d, candidate, firmware, healthTitle: health.title })}
      >
        <Icon name="chev" tone="details" />
      </button>
    </div>
    <span class="row-snooze" class:snoozed={!!d.snooze_until}>
      <Snooze item={d} scope="devices" {admin} {refresh} icon badge={false} />
    </span>
    {#if canTrust}
      <button
        class="action"
        title={'Verify ' + d.pin_transport.toUpperCase() + ' fingerprint for ' + d.ip}
        aria-label={'Trust ' + d.pin_transport.toUpperCase() + ' pin for ' + d.ip}
        onclick={() => editor.trust(d)}
      >
        Trust
      </button>
    {/if}
    {#if http}<label for={details}>
        <small class="gold warning" title="HTTP sends credentials without encryption">
          HTTP does not encrypt credentials. Enable HTTPS on the radio.
        </small>
      </label>{/if}
  </li>
{/snippet}

<Live {load} label="sites">
  {#snippet children(data, refresh)}
    {@const site = data.sites.find((s) => s.id === selected)}
    {@const filterCount = Number(filter !== 'All') + Number(!!vendor) + Number(!!role) + Number(!!site)}
    {@const allRows = data.groups.flatMap((g) => g.rows)}
    {@const vendors = [...new Set(allRows.map((r) => r.d.vendor?.toLowerCase()).filter(Boolean))]}
    {@const presentRoles = roles.filter(([value]) => allRows.some((r) => r.d.role === value))}
    {@const chosen = [
      filter !== 'All' && [filter, () => (filter = 'All')],
      vendor && [vendorLabel(vendor), () => (vendor = null)],
      role && [roles.find(([value]) => value === role)?.[1] ?? role, () => (role = null)],
      site && [site.name, () => (selected = null)],
    ].filter(Boolean)}
    {@const groups = data.groups
      .filter((g) => !site || g.site === site)
      .map((g) => ({ ...g, visible: filterRows(g.rows, active, term, { vendor, role }) }))
      .filter(
        (g) =>
          g.visible.length ||
          (!g.rows.length &&
            active === 'All' &&
            !vendor &&
            !role &&
            g.site.name.toLowerCase().includes(term)),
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
        <div class="search grow" title="Find a site or device">
          <Icon name="search" />
          <input
            type="search"
            placeholder="Search"
            aria-label="Find a site or device"
            bind:value={query}
          />
        </div>
        {#if route === 'fleet' || data.sites.length}
          <div class="filters">
            <button
              class="filter-toggle row iris"
              title={filtersOpen ? 'Hide filters' : 'Show filters'}
              aria-expanded={filtersOpen}
              aria-controls="fleet-filters"
              onclick={() => (filtersOpen = !filtersOpen)}
            >
              <Icon name="filter" />Filters
              {#if filterCount}<span class="total">
                  {filterCount}<span class="sr-only"> active</span>
                </span>{/if}
            </button>
            <div
              id="fleet-filters"
              class="popover surface"
              role="dialog"
              aria-label="Filters"
              hidden={!filtersOpen}
              use:dismiss={() => (filtersOpen = false)}
            >
              {#if route === 'fleet'}
                <fieldset>
                  <legend class="sub">Status</legend>
                  <div class="chips wrap">
                    {#each filters as [name, icon, label, hint]}
                      <button
                        aria-label={name}
                        title={hint}
                        aria-pressed={filter === name}
                        disabled={['No target', 'Out of date'].includes(name) &&
                          (!admin || data.targetError)}
                        onclick={() => (filter = filter === name ? 'All' : name)}
                      >
                        {#if icon}<Icon name={icon} />{/if}{label}
                      </button>
                    {/each}
                  </div>
                </fieldset>
              {/if}
              {#if vendors.length >= 2}
                <fieldset>
                  <legend class="sub">Vendor</legend>
                  <div class="chips wrap">
                    {#each vendors as v}
                      <button aria-pressed={vendor === v} onclick={() => (vendor = vendor === v ? null : v)}>
                        <VendorMark vendor={v} />{vendorLabel(v)}
                      </button>
                    {/each}
                  </div>
                </fieldset>
              {/if}
              {#if presentRoles.length >= 2}
                <fieldset>
                  <legend class="sub">Role</legend>
                  <div class="chips wrap">
                    {#each presentRoles as [value, label]}
                      <button aria-pressed={role === value} onclick={() => (role = role === value ? null : value)}>
                        {label}
                      </button>
                    {/each}
                  </div>
                </fieldset>
              {/if}
              {#if data.sites.length}
                <fieldset>
                  <label>
                    <span class="sub">Site</span>
                    <select aria-label="Site" bind:value={selected}>
                      <option value={null}>All sites</option>
                      {#each data.groups as g (g.site.id)}
                        <option value={g.site.id}>{g.site.name} · {g.rows.length}</option>
                      {/each}
                    </select>
                  </label>
                </fieldset>
              {/if}
              <div class="between">
                <button class="iris" disabled={!filterCount} onclick={clear}>Clear filters</button>
              </div>
            </div>
          </div>
        {/if}
        {#if data.sites.length}
          <a
            class="iris icon-button"
            href={fleetExportUrl()}
            download
            data-sveltekit-reload
            aria-label="Download fleet configs"
            title="Download fleet configs"
          >
            <Icon name="download" />
          </a>
        {/if}
        {#if !viewer}
          <button
            class="action row"
            title="Add radio"
            aria-label="Add radio"
            onclick={() => editor.open('radio')}
          >
            <Icon name="add" />Radio
          </button>
        {/if}
      </div>
      {#if data.targetError}
        <div role="alert">
          Firmware targets unavailable. <button class="iris" onclick={refresh}>Retry</button>
        </div>
      {/if}
      {#if filterCount}
        <ul class="active chips" aria-label="Active filters">
          {#each chosen as [label, remove] (label)}
            <li>
              <button aria-label={'Remove filter ' + label} onclick={remove}>
                {label}<Icon name="close" />
              </button>
            </li>
          {/each}
          <li><button class="iris" onclick={clear}>Clear</button></li>
        </ul>
      {/if}
      {#each groups as group (group.site.id)}
        {@const visibleIds = new Set(group.visible.map((row) => row.d.id))}
        <section class="surface">
          <div class="between site">
            <h2 class="row grow" title={'Site ' + group.site.name}>
              <Icon name="site" />{group.site.name}<span
                class="total"
                title={'Devices shown: ' + group.visible.length}
              >
                {group.visible.length}<span class="sr-only">
                  {group.visible.length === 1 ? ' device' : ' devices'}
                </span>
              </span>
            </h2>
            <span class="site-snooze" class:snoozed={!!group.site.snooze_until}>
              <Snooze item={group.site} scope="sites" {admin} {refresh} icon />
            </span>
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
          {#if group.site.name.trim().toLowerCase() === 'unassigned'}
            <p class="hint">Set SNMP sysLocation on a radio to assign it to a site.</p>
          {/if}
          {#if group.visible.length}
            <ul>
              {#each group.visible as row (row.d.id)}{@render device(row, visibleIds, refresh)}{/each}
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
  .filters {
    position: relative;
  }
  .popover {
    position: absolute;
    top: calc(100% + 6px);
    right: 0;
    z-index: 2;
    width: min(360px, calc(100vw - 2 * var(--pad)));
    max-height: 70dvh;
    overflow: auto;
    padding: 12px 14px;
    display: grid;
    gap: 12px;
    background: var(--card-bg);
    border: 1px solid var(--line);
    border-radius: var(--radius);
    box-shadow: var(--shadow);
  }
  .popover[hidden] {
    display: none;
  }
  .popover select {
    font-size: 16px;
    width: 100%;
  }
  .active {
    flex-wrap: wrap;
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
    box-shadow: var(--glaze);
  }
  .chips [aria-pressed='true'] {
    background: var(--soft);
    color: var(--iris);
    box-shadow: inset 0 0 0 2px var(--iris);
  }
  .surface {
    overflow: clip;
  }
  .site {
    flex-wrap: wrap;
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
  .hint {
    margin: 0;
    padding: 4px 14px 8px;
    font-size: 13px;
    color: var(--muted);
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
    grid-template-columns: 208px minmax(0, 1fr) 134px 172px 44px 66px 44px 44px;
    align-items: center;
    gap: 0 8px;
    border-top: 1px solid var(--line);
    padding: 0 6px 0 var(--indent);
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
  .radio > .action {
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
    z-index: 1;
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
  .radio label,
  .identity,
  .info {
    display: contents;
  }
  .radio label {
    font-weight: inherit;
    cursor: pointer;
  }
  .radio label > :global(*) {
    position: relative;
    z-index: 1;
  }
  .info .icon-button {
    grid-column: 8;
  }
  .row-snooze {
    grid-column: 7;
    grid-row: 1;
    position: relative;
    z-index: 1;
    display: flex;
  }
  .info .icon-button::before {
    content: '';
    position: absolute;
    inset: 0;
  }
  .info .icon-button:hover:not(:disabled) {
    filter: none;
  }
  .radio:has(.info .icon-button:hover, label:hover) {
    background: var(--soft);
  }
  .radio > .action {
    grid-column: 6;
    grid-row: 1;
  }
  .hostname {
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    font-weight: 600;
  }
  .model {
    font-size: 14px;
  }
  .model :global(svg) {
    width: 18px;
    height: 18px;
  }
  button.firmware {
    position: relative;
    z-index: 1;
    color: var(--iris);
    font-weight: 550;
  }
  button.firmware:hover .version {
    text-decoration: underline;
  }
  .firmware {
    display: flex;
    align-items: center;
    gap: 4px;
    flex-wrap: wrap;
    min-width: 0;
    color: var(--muted);
    font-size: 13px;
  }
  @media (min-width: 761px) {
    .radio:not(:has(> .action)) .signals {
      grid-column: 5/7;
    }
    .radio:has(> .action) .signals:not(:empty) {
      grid-area: 2/2/3/7;
    }
    .info .icon-button {
      grid-row: 1;
    }
  }
  /* Snooze icons show on row hover, keyboard focus and touch; an active snooze stays visible. */
  .row-snooze:not(.snoozed),
  .site-snooze:not(.snoozed) {
    opacity: 0;
  }
  .radio:hover .row-snooze,
  .site:hover .site-snooze,
  .row-snooze:focus-within,
  .site-snooze:focus-within {
    opacity: 1;
  }
  @media (hover: none) {
    .row-snooze,
    .site-snooze {
      opacity: 1 !important;
    }
  }
  .site-snooze {
    display: flex;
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
  @media (min-width: 761px) and (max-width: 859px) {
    .radio {
      grid-template-columns: 204px minmax(0, 1fr) 126px 160px 0 56px 44px 44px;
      column-gap: 4px;
    }
    .radio:not(:has(> .action)) .signals:not(:empty) {
      grid-area: 2/2/3/7;
    }
    .model {
      font-size: 13px;
    }
    .radio > .action {
      padding-inline: 8px;
    }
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
    .toolbar {
      position: relative;
    }
    .filters {
      position: static;
    }
    .popover {
      left: 0;
      right: 0;
      width: auto;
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
      --indent: 8px;
      grid-template-columns: minmax(0, 1fr) minmax(0, 1fr) auto 44px 44px;
      gap: 0 4px;
      padding: 0 2px 0 var(--indent);
    }
    .identity {
      display: flex;
      grid-area: 1/1/2/3;
      align-items: center;
      flex-wrap: wrap;
      gap: 0 8px;
    }
    .address {
      gap: 0 4px;
      max-width: 100%;
    }
    .hostname {
      flex: 1 1 68px;
      font-size: 13px;
    }
    .hostname:empty {
      display: none;
    }
    .model {
      grid-area: 2/1;
      font-size: 13px;
    }
    .firmware {
      grid-area: 2/2/3/6;
      font-size: 12px;
    }
    .firmware small {
      font-size: 12px;
    }
    .signals {
      grid-area: 3/1/4/6;
      padding-left: 25px;
    }
    .child .signals {
      padding-left: 47px;
    }
    .child::before {
      height: 22px;
    }
    .row-snooze {
      grid-area: 1/4;
    }
    .info .icon-button {
      grid-area: 1/5;
    }
    .radio > .action {
      grid-area: 1/3;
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
  }
</style>
