<script>
  import Load from './Load.svelte';
  import Row from './Row.svelte';
  import { api, flatten, time, count } from './api';
  let { route } = $props();
  let query = $state(''),
    selected = $state(null);
  let term = $derived(query.trim().toLowerCase());
  const problem = (d) =>
    d.pending_fingerprint || d.status !== 'online' || d.last_error || d.snmp_location_mismatch;
  function matches(d) {
    return [d.ip, d.model, d.vendor, d.role, d.firmware_version, d.status]
      .join(' ')
      .toLowerCase()
      .includes(term);
  }
  function visible(group) {
    if (route !== 'alerts' && !term)
      return [...group.aps, ...group.routers, ...group.switches, ...group.unlinked_cpes];
    return flatten(group).filter(
      (d) =>
        (route !== 'alerts' || problem(d)) && (group.name.toLowerCase().includes(term) || matches(d)),
    );
  }
  function address(d) {
    const value = d.ip.includes(':') ? '[' + d.ip + ']' : d.ip;
    return 'https://' + value + '/';
  }
</script>

{#snippet device(d)}
  <details class="device">
    <summary class="between">
      <span class="grow">
        {d.ip}<small>
          {d.role.toUpperCase()} · {d.model}{d.cpes ? ' · ' + count(d.cpes.length, 'CPE') : ''}
        </small>
      </span>
      <span class:gold={!!problem(d)}>{d.pending_fingerprint ? 'Trust pending' : d.status}</span>
    </summary>
    <div class="stack inset">
      <a href={address(d)} target="_blank" rel="noopener noreferrer">{d.ip} ↗</a>
      <span>{d.vendor} · Firmware {d.firmware_version || 'unknown'}</span>
      <small>Last seen {time(d.last_seen_at ?? d.last_seen)}</small>
      {#if d.last_error}<span class="gold">{d.last_error.replaceAll('_', ' ')}</span>{/if}
      {#if d.snmp_location_mismatch}<span class="gold">
          Radio reports {d.observed_snmp_location}. Check the site assignment.
        </span>{/if}
      <a href="/#fleet">Manage radio and trust in current console →</a>
      {#if d.cpes?.length}<h3>Connected CPEs</h3>
        {#each d.cpes as child (child.id)}{@render device(child)}{/each}{/if}
    </div>
  </details>
{/snippet}
<Load load={() => api('topology')} label="sites">
  {#snippet children(data, refresh)}
    {@const site = data.sites.find((s) => s.id === selected)}
    <div class="stack">
      <div class="row">
        <input
          type="search"
          class="grow"
          placeholder="Find a site or device"
          aria-label="Find a site or device"
          bind:value={query}
        /><button class="iris" onclick={refresh}>Refresh</button>
      </div>
      {#if site}<button class="iris" onclick={() => (selected = null)}>‹ All sites</button>
        <h2>{site.name}</h2>{/if}
      <div class="surface">
        {#if route === 'alerts' || site || term}
          {#each (site ? [site] : data.sites)
            .map((group) => ({ group, devices: visible(group) }))
            .filter((entry) => entry.devices.length) as { group, devices } (group.id)}
            {#if !site}<h3 class="inset">{group.name}</h3>{/if}
            {#each devices as d (d.id)}{@render device(d)}{/each}
          {:else}<p class="inset">
              {route === 'alerts' ? 'No matching alerts.' : 'No matching radios.'}
            </p>{/each}
        {:else}
          {#each data.sites as s (s.id)}
            {@const devices = flatten(s)}
            {@const issues = devices.filter(problem).length}
            <Row
              title={s.name}
              sub={count(devices.length, 'device')}
              tag={issues ? issues + ' to check' : devices.length ? 'Online' : 'Empty'}
              tone={issues ? 'gold' : ''}
              icon="site"
              onclick={() => (selected = s.id)}
            />
          {:else}<p class="inset">No sites yet. Add a radio to start discovery.</p>{/each}
        {/if}
      </div>
      <a href="/#fleet">Manage radios, sites and credentials in current console →</a>
    </div>
  {/snippet}
</Load>
