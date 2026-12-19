<script>
  import GlassChoices from '../lib/GlassChoices.svelte';
  import './console.css';
  import { followGloss } from '../lib/liquid-glass/gloss';
  import { glassTabs } from '../lib/liquid-glass/tabs';
  import { tick } from 'svelte';
  import { api, tabs, firmware, section, currentRoute, titles, go } from '../lib/api';
  import Icon from '../lib/Icon.svelte';
  import Load from '../lib/Load.svelte';
  import Stop from '../lib/Stop.svelte';
  import Work from '../lib/Work.svelte';
  import Overview from '../lib/Overview.svelte';
  import Fleet from '../lib/Fleet.svelte';
  import Firmware from '../lib/Firmware.svelte';
  import Config from '../lib/Config.svelte';
  import More from '../lib/More.svelte';
  let hash = $state(location.hash),
    route = $derived(currentRoute(hash)),
    recent = $state.raw(null),
    stopped = $state(null),
    main;
  let tab = $derived(section(route));
  async function navigate() {
    hash = location.hash;
    await tick();
    window.scrollTo(0, 0);
    main?.focus({ preventScroll: true });
  }
</script>

<svelte:window onhashchange={navigate} onpointermove={followGloss} />
<Load load={() => api('users/me')} label="your account">
  {#snippet children(user)}
    {@const admin = user.role === 'admin'}
    {@const viewer = user.role === 'viewer'}
    <header>
      <button class="brand row" onclick={() => go('overview')}>
        <img src="/static/favicon.svg" alt="" width="26" height="26" />SixtyOps
      </button>
      <span class="account grow">{user.username}<small>{user.role}</small></span>
      {#if admin && route === 'overview'}<Work bind:recent />{/if}
      <Stop {admin} bind:stopped />
    </header>
    <main tabindex="-1" bind:this={main}>
      {#if user.dev_bench_key_enabled}
        <span class="bench-warning" role="status">Dev bench key active</span>
      {/if}
      {#if Object.hasOwn(firmware, route)}
        <GlassChoices
          label="Firmware"
          options={Object.entries(firmware)}
          value={route}
          onchange={go}
          pages
        />
      {:else if route !== tab}
        <button class="iris row" onclick={() => go(tab)}>‹ {tabs[tab]}</button>
      {/if}
      {#key hash}
        <h1
          class:fleet-title={route === 'fleet'}
          class:sr-only={route === 'overview' || Object.hasOwn(firmware, route)}
        >
          {titles[route]}
        </h1>
        {#if tab === 'overview'}
          <Overview {admin} {stopped} {recent} />
        {:else if tab === 'fleet'}
          <Fleet {route} {admin} {viewer} {stopped} />
        {:else if tab === 'versions'}
          <Firmware {route} {viewer} {admin} {stopped} />
        {:else if tab === 'config'}
          <Config {route} {stopped} {admin} />
        {:else}
          <More {route} {admin} {user} />
        {/if}
      {/key}
    </main>
    <nav class="glass-tabs" aria-label="Main">
      {#each Object.entries(tabs) as [id, name]}
        <button aria-current={tab === id ? 'page' : undefined} onclick={() => go(id)}>
          {#if tab === id}<span class="nav-lens" aria-hidden="true"></span>{/if}
          <Icon name={id === 'versions' ? 'firmware' : id === 'overview' ? 'home' : id} /><span>
            {name}
          </span>
        </button>
      {/each}
      <canvas aria-hidden="true" use:glassTabs={tab}></canvas>
    </nav>
  {/snippet}
</Load>

<style>
  @media (max-width: 760px) {
    .fleet-title {
      position: absolute;
      clip-path: inset(50%);
      height: 1px;
      width: 1px;
      overflow: hidden;
      margin: 0;
    }
  }
  .bench-warning {
    display: inline-block;
    background: var(--warning-bg);
    color: var(--warning-text);
    border-radius: 4px;
    padding: 0.25rem 0.5rem;
  }
</style>
