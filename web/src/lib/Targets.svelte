<script>
  import { api, time, VENDOR_LABEL } from './api';
  import { choices, verifying } from './releases';
  import Confirm from './Confirm.svelte';
  let { catalog, refresh, vendor = $bindable(), family = $bindable() } = $props();
  let showBetas = $state(false);
  const defaultPolicy = (f) => !f.target?.pinned && (f.min_days_between_updates ?? 0) === 0;
  const visible = $derived(catalog.families.filter((f) => f.device_count > 0 || !defaultPolicy(f)));
  const vendors = $derived([...new Set(visible.map((f) => f.vendor))]);
  const stored = (f) => (f.target?.pinned ? f.target.version : 'follow');
  const listed = (image) =>
    showBetas || image.current || image.pending || (image.downloaded && image.channel !== 'beta');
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
  let pinning = $state(false),
    security = $state(false);
  // Refresh while a pinned image downloads. The server binds the SHA-256 after verification.
  $effect(() => {
    if (!verifying(catalog)) return;
    const timer = setInterval(refresh, 5000);
    return () => clearInterval(timer);
  });
  async function save(f, change) {
    busy = true;
    try {
      await api('firmware/targets', { vendor: f.vendor, family: f.family, ...change });
      await refresh();
    } finally {
      busy = false;
    }
  }
  function cadence(f, days) {
    pinning = false;
    dialog.ask(
      'Change update cadence?',
      f.label +
        (days
          ? ' devices must wait ' + days + ' days after a successful update.'
          : ' devices can update without a minimum interval.'),
      'Save cadence',
      () => save(f, { min_days_between_updates: days }),
    );
  }
  function override(f) {
    pinning = false;
    const bypass = !f.target.security_override;
    dialog.ask(
      bypass ? 'Bypass cadence?' : 'Apply cadence?',
      f.label + ' · ' + f.target.version + '. Firmware Hold still applies.',
      bypass ? 'Bypass cadence' : 'Apply cadence',
      () => save(f, { expected_sha256: f.target.sha256, security_override: bypass }),
    );
  }
  function select(f, image) {
    pinning = !image.follow && image.downloaded && (f.min_days_between_updates ?? 0) > 0;
    security = false;
    const downgrade = !!image.requires_downgrade;
    const label = image.follow
      ? 'Follow latest stable'
      : downgrade
        ? 'Confirm downgrade'
        : image.downloaded
          ? 'Pin version'
          : 'Download and pin';
    const detail =
      f.label +
      ' · ' +
      image.version +
      '. ' +
      (downgrade
        ? 'Pin this exact version. It is older than a running radio or the current release. Downgrading may reset settings. '
        : '') +
      (image.downloaded || image.follow
        ? ''
        : 'Manager downloads and verifies the image first. Rollouts wait until it passes. ') +
      'This does not arm the rollout.';
    dialog.ask(
      downgrade ? 'Downgrade to ' + image.version + '?' : 'Change firmware target?',
      detail,
      label,
      () =>
        save(f, {
          version: image.follow ? null : image.version,
          expected_sha256: image.follow || !image.downloaded ? undefined : image.sha256,
          allow_downgrade: downgrade,
          security_override: pinning && security,
        }),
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
  <label class="row">
    <input type="checkbox" bind:checked={showBetas} />Show betas and undownloaded
  </label>
  <div class="vendors" role="tablist" aria-label="Firmware vendors">
    {#each vendors as name, index}
      {@const total = visible
        .filter((f) => f.vendor === name)
        .reduce((sum, f) => sum + f.device_count, 0)}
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
        <span class="count">· {total}</span>
      </button>
    {/each}
  </div>
  <div class="surface" role="tabpanel" id="vendor-panel" aria-labelledby={'vendor-' + active}>
    {#each visible.filter((f) => f.vendor === active) as f (f.family)}
      {@const options = choices(f)}
      {@const shown = options.filter(listed)}
      {@const days = f.min_days_between_updates ?? 0}
      {@const linked = vendor === active && family === f.family}
      {@const current = stored(f)}
      {@const latest = f.latest_stable}
      <div class="item" class:linked tabindex="-1" use:focusFamily={linked}>
        <div class="family">
          <div>
            <h2 title={f.models.join(', ')}>{f.label}</h2>
            <small>{f.device_count} {f.device_count === 1 ? 'radio' : 'radios'}</small>
          </div>
          <div>
            <select
              title={'Change target for ' + f.label}
              aria-label={'Target version for ' + f.label}
              disabled={busy}
              onchange={(event) => {
                const picker = event.currentTarget;
                const image = shown.find((o) => (o.follow ? 'follow' : o.version) === picker.value);
                picker.value = current;
                if (!image || image.current || image.pending === 'downloading') return;
                if (image.follow)
                  select(f, { follow: true, version: latest.version, sha256: latest.sha256 });
                else select(f, image);
              }}
            >
              {#if shown.some((o) => o.follow)}
                {@const follow = shown.find((o) => o.follow)}
                <option value="follow" selected={!f.target?.pinned}>
                  Follow latest stable (now {follow.version})
                </option>
              {:else}
                <option value="follow" selected={!f.target?.pinned} disabled>
                  Follow latest stable (none available)
                </option>
              {/if}
              {#each shown.filter((o) => !o.follow) as image}
                <option
                  value={image.version}
                  disabled={image.pending === 'downloading'}
                  selected={f.target?.pinned && f.target.version === image.version}
                >
                  {image.pending
                    ? 'Pinned: ' + image.version
                    : image.downloaded
                      ? 'Pinned: ' + image.version + (image.requires_downgrade ? ' (downgrade)' : '')
                      : image.version + ' · download and pin'}
                </option>
              {/each}
              {#if f.target?.pinned && !shown.some((o) => !o.follow && o.version === f.target.version)}
                <option value={f.target.version} selected>Pinned: {f.target.version}</option>
              {/if}
            </select>
            {#if f.target?.pinned && latest && latest.version !== f.target.version}
              <small>Latest: {latest.version}</small>
            {/if}
            {#if f.target?.verification_state === 'downloading'}
              <small role="status">Downloading</small>
            {:else if f.target?.verification_state === 'verify_failed'}
              <small class="gold" role="alert" title={f.target.verification_error}>Verify failed</small>
              <button
                disabled={busy}
                title={f.target.verification_error}
                onclick={() =>
                  save(f, { version: f.target.version, allow_downgrade: f.target.downgrade_confirmed })}
              >
                Retry download
              </button>
            {/if}
            {#if f.target?.downgrade_confirmed}<small
                class="gold"
                title="Downgrade confirmed for this target"
              >
                Downgrade confirmed
              </small>{/if}
          </div>
          <div class="cadence">
            <label class="cadence-pick">
              Cadence
              <select
                class="fit"
                aria-label={'Cadence for ' + f.label}
                disabled={busy}
                onchange={(event) => {
                  const picker = event.currentTarget;
                  const next = Number(picker.value);
                  picker.value = String(days);
                  cadence(f, next);
                }}
              >
                {#each [...new Set([0, 30, 60, 90, 180, days])].sort((a, b) => a - b) as value}
                  <option {value} selected={days === value}>{value ? value + 'd' : 'Always'}</option>
                {/each}
              </select>
            </label>
            {#if f.target?.pinned && days > 0 && f.target.verification_state === 'verified'}
              <label>
                <input
                  type="checkbox"
                  disabled={busy}
                  checked={f.target.security_override}
                  onchange={(event) => {
                    event.currentTarget.checked = f.target.security_override;
                    override(f);
                  }}
                />Security update (bypass cadence)
              </label>
            {/if}
          </div>
        </div>
      </div>
    {/each}
  </div>
{:else}<p class="card">No radios yet. Firmware families appear when a radio joins the fleet.</p>{/if}
<Confirm bind:this={dialog}>
  {#if pinning}
    <label>
      <input type="checkbox" disabled={busy} bind:checked={security} />Security update (bypass cadence)
    </label>
  {/if}
</Confirm>

<style>
  label {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .row {
    margin: 8px 0;
  }
  .cadence {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 8px;
  }
  .count {
    color: var(--muted);
  }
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
    grid-template-columns: minmax(0, 1.3fr) minmax(220px, 1.2fr) auto;
    gap: 8px 12px;
    align-items: center;
  }
  .family h2 {
    font-size: 15px;
  }
  .linked {
    box-shadow: inset 4px 0 var(--iris);
  }
  .family select:not(.fit) {
    width: 100%;
    color: var(--iris);
  }
  @media (max-width: 600px) {
    .family {
      grid-template-columns: 1fr;
    }
  }
</style>
