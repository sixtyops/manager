<script>
  import Live from './Live.svelte';
  import Inventory from './Inventory.svelte';
  import Snapshots from './Snapshots.svelte';
  import Recovery from './Recovery.svelte';
  import Confirm from './Confirm.svelte';
  import ConfigJob from './ConfigJob.svelte';
  import Row from './Row.svelte';
  import { api, flatten, time, count, radioUrl } from './api';
  let { route, admin, viewer, stopped } = $props();
  let editor = $state(),
    dialog,
    job = $state(null);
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
  const offlineCpes = $derived(route === 'offline-cpes');
  function visible(group) {
    if (offlineCpes)
      return flatten(group).filter(
        (d) =>
          d.role === 'cpe' &&
          d.status === 'offline' &&
          (group.name.toLowerCase().includes(term) || matches(d)),
      );
    if (route !== 'alerts' && !term)
      return [...group.aps, ...group.routers, ...group.switches, ...group.unlinked_cpes];
    return flatten(group).filter(
      (d) =>
        (route !== 'alerts' || problem(d)) && (group.name.toLowerCase().includes(term) || matches(d)),
    );
  }
</script>

{#snippet device(d, refresh)}
  {@const http = d.last_error === 'https_disabled'}
  {@const href = radioUrl(d.ip, http)}

  <details class="device">
    <summary class="between">
      <span class="grow">
        {d.ip}<small>
          {d.role.toUpperCase()} · {d.model}{d.cpes ? ' · ' + count(d.cpes.length, 'CPE') : ''}
        </small>
      </span>
      <span class:gold={!!problem(d) && !offlineCpes}>
        {d.pending_fingerprint ? 'Trust pending' : d.status}
      </span>
    </summary>
    <div class="stack inset">
      {#if href}
        {#if http}<span class="gold">
            HTTPS is disabled. HTTP does not encrypt credentials. Enable HTTPS on the radio.
          </span>{/if}
        <a {href} target="_blank" rel="noopener noreferrer">
          {http ? 'Open HTTP login · ' : ''}{d.ip} ↗
        </a>
      {/if}
      <span>{d.vendor} · Firmware {d.firmware_version || 'unknown'}</span>
      <small>Last seen {time(d.last_seen_at ?? d.last_seen)}</small>
      {#if d.last_error}<span class="gold">{d.last_error.replaceAll('_', ' ')}</span>{/if}
      {#if d.snmp_location_mismatch}<span class="gold">
          Radio reports {d.observed_snmp_location}. Check the site assignment.
        </span>{/if}
      {#if admin && d.pending_fingerprint}
        <button class="action" onclick={() => editor.trust(d)}>Trust this radio</button>
      {/if}
      {#if !viewer && d.snmp_location_mismatch}
        <button
          class="iris"
          onclick={() =>
            dialog.ask('Use reported site?', d.observed_snmp_location, 'Use radio site', async () => {
              await api(`devices/${d.id}/sync-site-from-snmp`, {});
              await refresh();
            })}
        >
          Use radio site
        </button>
        {#if admin}<button
            onclick={() =>
              dialog.ask(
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
      {#if !viewer}<div class="between">
          <button class="iris" onclick={() => editor.open('radio', d)}>Edit radio</button>
          <button class="red" onclick={() => editor.remove(d)}>Remove radio</button>
        </div>{/if}
      {#if d.cpes?.length}<h3>Connected CPEs</h3>
        {#each d.cpes as child (child.id)}{@render device(child, refresh)}{/each}{/if}
    </div>
  </details>
{/snippet}
<Live load={() => api('topology')} label="sites">
  {#snippet children(data, refresh)}
    {@const site = data.sites.find((s) => s.id === selected)}
    <div class="stack">
      {#if admin}<Recovery compact />{/if}
      {#if !viewer}
        <Inventory bind:this={editor} sites={data.sites} {refresh} {admin} />
        <div class="between">
          <button class="action" onclick={() => editor.open('radio')}>Add radio</button>
          <button class="iris" onclick={() => editor.open('site')}>Add site</button>
        </div>
      {/if}
      {#if admin && !site && !term && !offlineCpes}
        {@const pins = data.sites
          .flatMap(flatten)
          .filter((d) => d.pending_fingerprint && ['tls', 'ssh'].includes(d.pin_transport))}
        {#if pins.length}
          <section class="surface" aria-label="Pending trust">
            {#each pins as d (d.id)}
              <div class="item between wrap">
                <span>{d.ip}<small>{d.model} · Trust pending</small></span>
                <button
                  class="action"
                  aria-label={'Review ' + d.pin_transport.toUpperCase() + ' pin for ' + d.ip}
                  onclick={() => editor.trust(d)}
                >
                  Review {d.pin_transport.toUpperCase()} pin
                </button>
              </div>
            {/each}
          </section>
        {/if}
      {/if}
      {#if job}
        <p>Set SNMP location to {job.target_location}</p>
        <ConfigJob {job} {stopped} />
      {/if}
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
        <div class="between">
          <h2>{site.name}</h2>
          {#if !viewer}<button class="iris" onclick={() => editor.open('site', site)}>Edit site</button>
            {#if !flatten(site).length}<button class="red" onclick={() => editor.remove(site, true)}>
                Remove site
              </button>{/if}{/if}
        </div>{/if}
      <div class="surface">
        {#if route === 'alerts' || offlineCpes || site || term}
          {#each (site ? [site] : data.sites)
            .map((group) => ({ group, devices: visible(group) }))
            .filter((entry) => entry.devices.length) as { group, devices } (group.id)}
            {#if !site}<h3 class="inset">{group.name}</h3>{/if}
            {#each devices as d (d.id)}{@render device(d, refresh)}{/each}
          {:else}<p class="inset">
              {offlineCpes
                ? 'No matching offline CPEs.'
                : route === 'alerts'
                  ? 'No matching alerts.'
                  : 'No matching radios.'}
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
    </div>
  {/snippet}
</Live>

<Confirm bind:this={dialog} />
