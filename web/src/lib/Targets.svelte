<script>
  import { api, time, VENDOR_LABEL } from './api';
  import { choices } from './releases';
  import Confirm from './Confirm.svelte';
  let { catalog, refresh } = $props();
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
{#each [...new Set(catalog.families.map((f) => f.vendor))] as vendor}
  <section class="surface">
    <h2 class="inset">{VENDOR_LABEL[vendor] || vendor}</h2>
    {#each catalog.families.filter((f) => f.vendor === vendor) as f}
      {@const options = choices(f)}
      {@const direct = options.filter(
        (i) => i.stable || (i.requires_downgrade && !i.current && i.version === f.target?.version),
      )}
      <div class="item">
        <div class="between">
          <span>{f.label}<small>{f.models.join(', ')}</small></span>
          <span class="right">
            {f.target?.version || 'No target'}<small>
              {!f.target
                ? ''
                : f.target.downgrade_confirmed
                  ? 'Downgrade confirmed'
                  : f.target.pinned
                    ? 'Pinned'
                    : 'Latest stable'}
            </small>
          </span>
        </div>
        {#each direct as action}<button
            class="red"
            disabled={busy || !action.downloaded}
            onclick={() => select(f, action)}
          >
            Downgrade to {action.version}{action.stable ? ' · Latest stable' : ''}
          </button>{/each}
        {#if options.length > direct.length}
          <details>
            <summary class="iris">Choose version ▾</summary>
            {#each options.filter((i) => !direct.includes(i)) as image}
              <button
                class="item between"
                class:red={image.requires_downgrade}
                disabled={busy || !image.downloaded || image.current}
                onclick={() => select(f, image)}
              >
                <span>{image.version} · {image.channel}</span>
                <span>
                  {!image.downloaded
                    ? 'Not downloaded'
                    : image.current
                      ? 'Pinned'
                      : image.follow
                        ? 'Follow latest stable'
                        : image.requires_downgrade
                          ? 'Downgrade'
                          : 'Pin version'}
                </span>
              </button>
            {/each}
          </details>
        {/if}
      </div>
    {/each}
  </section>
{:else}<p>No vendor families configured.</p>{/each}
<Confirm bind:this={dialog} />
