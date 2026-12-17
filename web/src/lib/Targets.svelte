<script>
  import { api, time, VENDOR_LABEL } from './api';
  import { choices } from './releases';
  import Confirm from './Confirm.svelte';
  let { catalog, refresh, vendor = $bindable(), family = $bindable() } = $props();
  const vendors = $derived([...new Set(catalog.families.map((f) => f.vendor))]);
  const active = $derived(vendors.includes(vendor) ? vendor : vendors[0]);
  function focusFamily(node, matched) {
    if (matched) {
      const picker = node.querySelector('select:enabled');
      (picker ?? node).focus({ preventScroll: true });
      node.scrollIntoView({ block: 'center' });
    }
  }
  function changeVendor(index) {
    vendor = vendors[index];
    family = undefined;
  }
  function moveTab(event, index) {
    const next = {
      ArrowRight: (index + 1) % vendors.length,
      ArrowLeft: (index + vendors.length - 1) % vendors.length,
      Home: 0,
      End: vendors.length - 1,
    }[event.key];
    if (typeof next !== 'number') return;
    event.preventDefault();
    changeVendor(next);
    event.currentTarget.parentElement.children[next].focus();
  }
  let dialog,
    busy = $state(false),
    error = $state('');
  function select(f, image) {
    const downgrade = !!image.requires_downgrade;
    const label = image.follow
      ? 'Follow latest stable'
      : downgrade
        ? 'Confirm downgrade'
        : 'Pin version';
    const detail =
      f.label +
      ' · ' +
      image.version +
      '. ' +
      (downgrade
        ? 'Pin this exact version. It is older than a running radio or the current release. Downgrading may reset settings. '
        : '') +
      'This does not arm the rollout.';
    dialog.ask(
      downgrade ? 'Downgrade to ' + image.version + '?' : 'Change firmware target?',
      detail,
      label,
      async () => {
        busy = true;
        try {
          await api('firmware/targets', {
            vendor: f.vendor,
            family: f.family,
            version: image.follow ? null : image.version,
            allow_downgrade: downgrade,
          });
          await refresh();
        } finally {
          busy = false;
        }
      },
      downgrade,
    );
  }
  async function check() {
    busy = true;
    error = '';
    try {
      await api('firmware/fetch', {});
      await refresh();
    } catch (e) {
      error = e.message;
    } finally {
      busy = false;
    }
  }
</script>

<div class="between">
  <small>
    {catalog.last_checked_at ? 'Last checked ' + time(catalog.last_checked_at) : 'No firmware check yet'}
  </small>
  <button class="iris" disabled={busy} onclick={check}>{busy ? 'Checking…' : 'Check firmware'}</button>
</div>
{#if error}<p role="alert">{error}</p>{/if}
{#if vendors.length}
  <div class="vendors" role="tablist" aria-label="Firmware vendors">
    {#each vendors as name, index}
      {@const families = catalog.families.filter((f) => f.vendor === name)}
      {@const pinned = families.filter((f) => f.target?.pinned).length}
      {@const stable = families.filter((f) => f.target && !f.target.pinned).length}
      <button
        role="tab"
        aria-selected={active === name}
        tabindex={active === name ? 0 : -1}
        id={'vendor-' + name}
        aria-controls="vendor-panel"
        onclick={() => changeVendor(index)}
        onkeydown={(event) => moveTab(event, index)}
      >
        {VENDOR_LABEL[name] || name}
        <small>
          {[
            pinned && pinned + ' pinned',
            stable && stable + ' on stable',
            families.length - pinned - stable > 0 && families.length - pinned - stable + ' unset',
          ]
            .filter(Boolean)
            .join(' · ')}
        </small>
      </button>
    {/each}
  </div>
  <div class="surface" role="tabpanel" id="vendor-panel" aria-labelledby={'vendor-' + active}>
    {#each catalog.families.filter((f) => f.vendor === active) as f (f.family)}
      {@const options = choices(f)}
      {@const linked = vendor === active && family === f.family}
      <div class="item" class:linked tabindex="-1" use:focusFamily={linked}>
        <div class="family">
          <h2>{f.label}<small>{f.models.join(', ')}</small></h2>
          <span
            title={f.target
              ? (f.target.pinned ? 'Pinned to ' : 'Following stable release ') + f.target.version
              : 'No firmware target set'}
          >
            <small>{f.target?.pinned ? 'Pinned target' : 'Target'}</small>
            <b>{f.target?.version || 'No target'}</b>
            {#if f.target?.downgrade_confirmed}<small
                class="gold"
                title="Downgrade confirmed for this target"
              >
                Downgrade confirmed
              </small>{/if}
          </span>
          <span
            title={f.latest_stable?.version
              ? `Latest stable release ${f.latest_stable.version}`
              : 'No stable release available'}
          >
            <small>Latest stable</small>{f.latest_stable?.version || 'Unavailable'}
          </span>
          <select
            title={'Change target for ' + f.label}
            aria-label={'Target version for ' + f.label}
            disabled={busy || !options.length}
            onchange={(event) => {
              const picker = event.currentTarget;
              const image = options[picker.selectedIndex - 1];
              picker.selectedIndex = 0;
              if (image && image.downloaded && !image.current) select(f, image);
            }}
          >
            <option disabled selected>{options.length ? 'Choose version' : 'No releases'}</option>
            {#each options as image}
              <option value={image.version} disabled={!image.downloaded || image.current}>
                {image.version} · {image.stable ? 'Latest stable' : image.channel} ·
                {!image.downloaded
                  ? 'Not downloaded'
                  : image.current
                    ? 'Pinned'
                    : image.follow
                      ? 'Follow latest stable'
                      : image.requires_downgrade
                        ? 'Downgrade'
                        : 'Pin version'}
              </option>
            {/each}
          </select>
        </div>
      </div>
    {/each}
  </div>
{:else}<p>No vendor families configured.</p>{/if}
<Confirm bind:this={dialog} />

<style>
  .vendors {
    display: flex;
    gap: 4px;
    background: var(--card-bg);
    border-radius: var(--radius);
    padding: 4px;
  }
  .vendors button {
    flex: 1;
    min-width: 0;
    border-radius: 12px;
    padding: 5px;
    text-align: center;
  }
  .vendors [aria-selected='true'] {
    background: var(--soft);
    color: var(--iris);
    box-shadow: inset 0 0 0 2px var(--iris);
  }
  .family {
    display: grid;
    grid-template-columns: 1.6fr 1fr 1fr minmax(160px, 1.2fr);
    gap: 8px;
    align-items: center;
  }
  .family h2 {
    font-size: 15px;
  }
  .linked {
    box-shadow: inset 4px 0 var(--iris);
  }
  .family select {
    color: var(--iris);
  }
  @media (max-width: 600px) {
    .family {
      grid-template-columns: 1fr 1fr;
    }
    .family h2,
    .family select {
      grid-column: 1/-1;
    }
    .vendors small {
      font-size: 12px;
    }
  }
</style>
