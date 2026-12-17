<script>
  import Icon from './Icon.svelte';
  import { glassTabs } from './liquid-glass/tabs';
  let { label, options, value, onchange, pages = false, icons = false } = $props();
</script>

<div
  class="glass-tabs choices"
  class:firmware-bar={pages}
  class:with-icons={pages || icons}
  role="group"
  aria-label={label}
>
  {#each options as [id, name] (id)}
    <button
      type="button"
      aria-current={pages && value === id ? 'page' : undefined}
      aria-pressed={pages ? undefined : value === id}
      onclick={() => onchange(id)}
    >
      {#if value === id}<span class="nav-lens" aria-hidden="true"></span>{/if}
      {#if pages || icons}<Icon name={id === 'timing' ? 'config' : id} />{/if}
      <span>{name}</span>
    </button>
  {/each}
  <canvas aria-hidden="true" use:glassTabs={String(value)}></canvas>
</div>
