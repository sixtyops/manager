<script>
  import { dismissOutside } from './dismiss';
  import { onMount } from 'svelte';
  import { api, go, count, clock } from './api';
  import { startLabel, windowState, remaining, weatherStatus } from './work';
  import Icon from './Icon.svelte';

  let { recent = $bindable(null) } = $props();
  let dialog,
    timer,
    sequence = 0;
  let expanded = $state(false),
    error = $state(''),
    weather = $state();
  const work = $derived(recent?.work);
  const held = $derived(work?.status === 'held');
  const running = $derived(work?.status === 'running');
  const progress = $derived(running ? (work.current?.position ?? work.verified) + '/' + work.total : '');
  const label = $derived(error ? 'unavailable' : !recent ? 'loading' : work?.status || 'idle');
  const activity = $derived(('Firmware activity · ' + label + ' ' + progress).trim());
  const phases = {
    preflight: 'Preflight / backup',
    eligible: 'Ready to upload',
    staging: 'Uploading',
    staged: 'Uploaded',
    activating: 'Activating',
    rebooting: 'Rebooting',
    reconnecting: 'Reconnecting',
    verifying: 'Verifying',
  };

  async function refresh() {
    clearTimeout(timer);
    const request = ++sequence;
    if (document.hidden) return;
    if (expanded && weather !== null)
      weatherStatus(api).then((value) => {
        if (request === sequence) weather = value;
      });
    try {
      const value = await api('firmware/live');
      if (request !== sequence) return;
      recent = value;
      error = '';
    } catch (e) {
      if (request !== sequence) return;
      error = e.message;
      recent = null;
    }
    timer = setTimeout(refresh, expanded || running || recent?.counts?.active ? 2500 : 15000);
  }

  onMount(() => {
    refresh();
    document.addEventListener('visibilitychange', refresh);
    return () => {
      sequence++;
      clearTimeout(timer);
      document.removeEventListener('visibilitychange', refresh);
      recent = null;
    };
  });
</script>

<button
  class="activity row"
  class:held
  class:running
  class:red={error}
  aria-label={activity}
  title={activity}
  aria-haspopup="dialog"
  aria-expanded={expanded}
  onclick={() => {
    expanded = true;
    dialog.showModal();
    refresh();
  }}
>
  {#if held || error}⚠{:else}<Icon name={work?.status === 'queued' ? 'timing' : 'monitor'} />{/if}
  {#if running}{progress}{:else if held}Held{/if}
</button>

<dialog
  use:dismissOutside
  bind:this={dialog}
  aria-label="Firmware activity"
  onclose={() => {
    expanded = false;
    weather = undefined;
    refresh();
  }}
>
  <div class="stack">
    <div class="between">
      <h2>Firmware activity</h2>
      <button
        class="close"
        aria-label="Close activity"
        title="Close activity"
        onclick={() => dialog.close()}
      >
        <Icon name="close" />
      </button>
    </div>
    {#if error}
      <p role="alert">Could not refresh firmware activity. {error}</p>
      <button class="action" onclick={refresh}>Retry</button>
    {:else if !recent}
      <p role="status">Loading firmware activity…</p>
    {:else}
      {#if work}
        {@const radio = work.current}
        <div class="between wrap">
          <h3 class:gold={held}>
            {#if work.status === 'queued'}{recent.stopped
                ? 'Check Global Stop'
                : 'Armed — ' + startLabel(work, recent.now_ms)}
            {:else}Rollout {work.id} · {work.status}{/if}
          </h3>
          <b>
            {radio && work.status !== 'queued'
              ? radio.position + ' of ' + work.total
              : count(work.total, 'radio')}
          </b>
        </div>
        {#if held}<strong class="gold">
            {work.reason || 'Inspect the rollout before resuming.'}
          </strong>{/if}
        {#each recent.radios as active}
          <div class="radio">
            <div class="between wrap">
              <h3>{phases[active.phase] || active.phase}</h3>
              {#if active.elapsed_seconds != null}<b>{active.elapsed_seconds} s elapsed</b>{/if}
            </div>
            <b>{active.site || 'Unknown site'}</b>
            <p>{active.ip || 'Unknown IP'} · {active.model}</p>
            <p title={'Target version ' + active.target_version}>
              {active.starting_version || 'Unknown'} → {active.target_version}
            </p>
          </div>
        {:else}
          {#if radio && work.status !== 'queued'}
            <div>
              <b>{radio.ip || 'Radio ' + radio.id} · {radio.model}</b>
              <p title={'Target version ' + radio.to}>{radio.from || 'Unknown'} → {radio.to}</p>
            </div>
          {/if}
        {/each}
        <div class="counts">
          {#each Object.entries(recent.counts) as [name, value]}
            <div><b>{value}</b><small>{name}</small></div>
          {/each}
        </div>
        {#if held || recent.stopped}
          <small>Estimate paused</small>
        {:else}
          <small>About {remaining(recent)} min of update time left</small>
        {/if}
      {:else}<p>No active rollout.</p>{/if}
      <div class="row wrap gates">
        <span>Window {windowState(recent)}</span>
        <span class:red={recent.stopped}>Global Stop {recent.stopped ? 'on' : 'off'}</span>
        {#if weather}<span class:gold={!['ok', 'disabled'].includes(weather)}>
            Weather Guard {weather}
          </span>{/if}
        <small>Server {clock(recent.now_ms, 'UTC')} UTC</small>
      </div>
      {#if recent.recent.length}
        <section aria-label="Recent results">
          <h3>Recent results</h3>
          {#each recent.recent as item}
            <a class="between" href={'#progress/' + item.rollout_id}>
              <span>{item.ip || 'Radio ' + item.device_id} · {item.status}</span>
              <span>Rollout {item.rollout_id} ›</span>
            </a>
          {/each}
        </section>
      {/if}
      <button class="action" onclick={() => go('progress')}>Open Firmware →</button>
    {/if}
  </div>
</dialog>

<style>
  .activity,
  .close {
    min-width: 44px;
    justify-content: center;
  }
  .activity {
    border-radius: 24px;
    padding: 0 10px;
    gap: 5px;
    background: var(--card-bg);
    color: var(--muted);
  }
  .close {
    display: grid;
    place-items: center;
  }
  .running,
  .radio {
    background: var(--info-bg);
    color: var(--info-text);
  }
  .held {
    background: var(--warning-bg);
    color: var(--warning-text);
  }
  .activity.red {
    color: var(--danger-text);
  }
  .radio,
  .gates {
    padding: 10px;
    border-radius: 12px;
  }
  .gates {
    background: var(--bg);
    font-size: 14px;
  }
  .counts {
    display: grid;
    grid-template-columns: repeat(4, 1fr);
    text-align: center;
  }
  .counts b {
    font-size: 20px;
  }
  dialog {
    padding: 12px 16px 16px;
  }
  @media (max-width: 720px) {
    dialog {
      margin: auto auto 0;
      width: 100%;
      max-width: 100%;
      border-radius: var(--radius) var(--radius) 0 0;
      padding-bottom: calc(16px + env(safe-area-inset-bottom));
    }
  }
  @media (prefers-reduced-motion: no-preference) {
    .running :global(svg) {
      animation: pulse 2s ease-in-out infinite;
    }
    @keyframes pulse {
      50% {
        transform: scale(0.82);
      }
    }
  }
</style>
