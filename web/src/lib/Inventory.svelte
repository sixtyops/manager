<script>
  import { dismissOutside } from './dismiss';
  import { api, VENDOR_LABEL } from './api';
  import Icon from './Icon.svelte';
  import Confirm from './Confirm.svelte';
  let { sites, refresh, admin, viewer = false, details } = $props();
  let dialog,
    asker,
    radio = $state.raw(null),
    kind = $state(''),
    draft = $state({}),
    pending = $state(false),
    error = $state(''),
    notice = $state(''),
    pin = $state(null),
    failed = $state(false);
  const unsaved = $derived(
    kind === 'radio' && !viewer && !!(draft.username || draft.password || draft.ip !== (radio?.ip ?? '')),
  );
  export function open(mode, item = {}) {
    radio = mode === 'radio' && item.id ? item : null;
    kind = mode;
    draft = {
      id: item.id,
      ip: item.ip || '',
      username: '',
      password: '',
      role: item.role,
      site_id: item.site_id,
      parent_device_id: item.parent_device_id ?? null,
      name: item.name || '',
    };
    error = '';
    notice = '';
    reset();
    dialog.showModal();
  }
  function reset() {
    pin = null;
    failed = false;
  }
  export function dismiss() {
    dialog.close();
  }
  function close() {
    radio = null;
    draft.password = '';
    reset();
  }
  function endpoint(d) {
    if (!['tls', 'ssh'].includes(d.pin_transport))
      throw Error('Unknown trust method. Refresh and check the radio.');
    return { ip: d.ip, pin_transport: d.pin_transport, port: d.pin_transport === 'ssh' ? 22 : 443 };
  }
  export function trust(d) {
    const approved = endpoint(d);
    asker.ask(
      'Trust this radio?',
      d.ip +
        ' · ' +
        approved.pin_transport.toUpperCase() +
        ' port ' +
        approved.port +
        '\nCheck this fingerprint against a trusted record.\n' +
        d.pending_fingerprint,
      'Trust radio',
      async () => {
        await api(`devices/${d.id}/pin-approval`, {
          fingerprint: d.pending_fingerprint,
          approved_endpoint: approved,
        });
        await refresh();
      },
    );
  }
  export function remove(item, site = false) {
    dismiss();
    asker.ask(
      site ? 'Remove site?' : 'Remove radio?',
      site ? item.name : 'Remove ' + item.ip + ' from Manager?',
      site ? 'Remove site' : 'Remove radio',
      async () => {
        if (site) await api(`sites/${item.id}`, null, 'DELETE');
        else await api(`devices/${item.id}`, null, 'DELETE');
        await refresh();
      },
      true,
    );
  }
  async function save(mode = 'submit') {
    if (pending) return;
    pending = true;
    error = '';
    failed = false;
    try {
      const { id, ip, username, password, role, site_id, parent_device_id, name } = draft;
      if (kind === 'site') {
        if (id) await api(`sites/${id}`, { name: name.trim() }, 'PUT');
        else await api('sites', { name: name.trim() });
        notice = 'Site saved.';
      } else if (id) {
        if (Boolean(username.trim()) !== Boolean(password))
          throw Error('Enter both credentials or leave both blank.');
        await api(
          `devices/${id}`,
          {
            ip: ip.trim(),
            role,
            site_id,
            parent_device_id: role === 'cpe' ? parent_device_id : null,
            ...(password ? { username: username.trim(), password } : {}),
          },
          'PUT',
        );
        notice = 'Radio updated.';
      } else {
        if (mode === 'submit' && admin) {
          try {
            const probe = await api('devices/probe-tls', { ip: ip.trim() });
            const approved = endpoint(probe);
            if (approved.port !== probe.port || !/^[a-f0-9]{64}$/i.test(probe.fingerprint))
              throw Error('Cannot verify endpoint.');
            pin = { approved_endpoint: approved, approved_fingerprint: probe.fingerprint };
          } catch (e) {
            failed = true;
            throw e;
          }
          return;
        }
        if (mode === 'trust' && !pin) throw Error('Check the fingerprint again.');
        await api('devices', {
          ip: ip.trim(),
          username: username.trim(),
          password,
          ...(mode === 'trust' ? pin : {}),
        });
        notice = pin
          ? 'Radio added. Waiting for discovery.'
          : 'Radio added. Verify trust before connecting.';
      }
      dialog.close();
      await refresh();
    } catch (e) {
      error = e.message;
    } finally {
      pending = false;
    }
  }
</script>

{#if notice}<p aria-live="polite">{notice}</p>{/if}
<Confirm bind:this={asker} />
<dialog
  use:dismissOutside={() => unsaved}
  bind:this={dialog}
  aria-labelledby="inventory-title"
  oncancel={(e) => {
    if (pending) e.preventDefault();
  }}
  onclose={close}
>
  <div class="stack">
    <div class="between">
      <h2 id="inventory-title">
        {viewer ? 'Radio details' : (draft.id ? 'Edit ' : 'Add ') + (kind === 'site' ? 'site' : 'radio')}
      </h2>
      <button class="iris close" aria-label="Close" title="Close" disabled={pending} onclick={dismiss}>
        <Icon name="close" />
      </button>
    </div>
    {#if radio}
      <span>
        {#if radio.hostname}{radio.hostname} ·
        {/if}{radio.ip} · {VENDOR_LABEL[radio.vendor?.toLowerCase()] || radio.vendor}
        {radio.model} · <span title={radio.healthTitle}>{radio.status}</span>
        <small title={radio.firmware}>
          {radio.candidate ? `Firmware ${radio.firmware_version} → ${radio.candidate}` : radio.firmware}
        </small>
      </span>
    {/if}
    {#if !viewer}
      <form
        class="stack"
        onsubmit={(e) => {
          e.preventDefault();
          if (!pin) save();
        }}
      >
        <fieldset class="stack" disabled={pending || !!pin} oninput={reset}>
          {#if kind === 'site'}<label>Site name<input required bind:value={draft.name} /></label>
          {:else}
            <label>IP address<input required autocomplete="off" bind:value={draft.ip} /></label>
            {#if draft.id}
              <label>
                Site<select bind:value={draft.site_id} onchange={() => (draft.parent_device_id = null)}>
                  {#each sites as site}<option value={site.id}>{site.name}</option>{/each}
                </select>
              </label>
              <label>
                Radio role<select bind:value={draft.role}>
                  <option value="ap">AP</option><option value="cpe">CPE</option><option value="router">
                    Router
                  </option>
                </select>
              </label>
              {#if draft.role === 'cpe'}
                <label>
                  Parent AP<select bind:value={draft.parent_device_id}>
                    <option value={null}>Unlinked</option>
                    {#each sites.find((s) => s.id === draft.site_id)?.aps ?? [] as ap}
                      {#if ap.id !== draft.id}<option value={ap.id}>{ap.ip}</option>{/if}
                    {/each}
                  </select>
                </label>
              {/if}
              <small>Leave both fields blank to keep current credentials.</small>
            {/if}
            <label>
              Radio username<input required={!draft.id} autocomplete="off" bind:value={draft.username} />
            </label>
            <label>
              Radio password<input
                required={!draft.id}
                type="password"
                autocomplete="new-password"
                bind:value={draft.password}
              />
            </label>
          {/if}
        </fieldset>
        {#if error}<p role="alert">{error}</p>{/if}
        {#if pin}
          <p>
            Check the {pin.approved_endpoint.pin_transport.toUpperCase()} fingerprint for {pin
              .approved_endpoint.ip} on port {pin.approved_endpoint.port} against a trusted record.
          </p>
          <code>{pin.approved_fingerprint}</code>
          <button type="button" disabled={pending} onclick={reset}>Edit details</button>
          <button type="button" class="action" disabled={pending} onclick={() => save('trust')}>
            Trust and connect
          </button>
        {:else}
          <button class="action" disabled={pending}>
            {kind === 'site'
              ? 'Save site'
              : draft.id
                ? 'Save radio'
                : admin
                  ? 'Check fingerprint'
                  : 'Add without trust'}
          </button>
          {#if failed}<button type="button" disabled={pending} onclick={() => save('untrusted')}>
              Add without trust
            </button>{/if}
        {/if}
        <button type="button" disabled={pending} onclick={() => dialog.close()}>Cancel</button>
      </form>
    {/if}
    {#if radio}
      {@render details?.(radio)}
      {#if !viewer}<button
          class="red row"
          title="Remove radio from Fleet"
          disabled={pending}
          onclick={() => remove(radio)}
        >
          <Icon name="trash" />Remove radio
        </button>{/if}
    {/if}
  </div>
</dialog>

<style>
  .close {
    display: grid;
    place-items: center;
    width: 44px;
  }
</style>
