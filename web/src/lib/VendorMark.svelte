<script>
  import { VENDOR_LABEL } from './api';
  let { vendor } = $props();
  const key = $derived(vendor?.toLowerCase());
  const name = $derived(Object.hasOwn(VENDOR_LABEL, key) ? VENDOR_LABEL[key] : null);
  const unknown = $derived(key === 'unknown');
</script>

{#if name}
  <svg viewBox="0 0 40 40" width="21" height="21" role="img" aria-label={name}>
    <title>{name}</title>
    {#if key === 'tachyon'}
      <circle class="tachyon" cx="20" cy="20" r="20" />
      <path
        fill="white"
        d="M10.6 11H18v2.5A1.5 1.5 0 0 1 16.5 15H7.6v-1a3 3 0 0 1 3-3Zm13 0A1.5 1.5 0 0 0 22 12.5v1.75a.75.75 0 0 1-.75.75H19.5a1.5 1.5 0 0 0-1.5 1.5v11a1.5 1.5 0 0 0 1.5 1.5H22V15.75a.75.75 0 0 1 .75-.75h6.65a3 3 0 0 0 3-3v-1Z"
      />
    {:else if key === 'ubiquiti'}
      <rect class="ubiquiti" width="40" height="40" rx="8" />
      <path
        fill="white"
        d="M8 8h6v12a6 6 0 0 0 12 0v-4h3v-3h3v3h-3v3h3v1a12 12 0 0 1-24 0ZM27 11h2v2h-2Zm3-3h2v2h-2Z"
      />
    {:else if key === 'cambium'}
      <circle class="cambium" cx="20" cy="20" r="19.5" stroke="white" />
      <path
        fill="white"
        d="M9 4Q5 17 15 28Q4 14 13 2L20 1Q6 12 17 27Q10 7 24 1L29 3Q12 8 19 26Q15 9 32 5L35 8A12 12 0 1 0 36 31L32 35Q17 37 10 24Q4 13 9 4Z"
      />
    {:else if key === 'mikrotik'}
      <path
        fill="currentColor"
        fill-rule="evenodd"
        d="M20 0 38 10v20L20 40 2 30V10ZM8 13l10 6v12l2 1 2-1V19l6-3.5V28l4-2V14L20 7l-4 2 9 5-5 3-9-5ZM8 17v9l4 2v-9Z"
      />
    {/if}
  </svg>
{:else if !unknown}
  {@const label = vendor || 'Unknown vendor'}
  <span class="vendor-name">{label}</span>
  <span class="initial" role="img" aria-label={label} title={label}>{[...label][0].toUpperCase()}</span>
{/if}

<style>
  .initial {
    display: none;
  }
  @media (max-width: 760px) {
    .vendor-name {
      display: none;
    }
    .initial {
      display: grid;
      place-items: center;
      flex: none;
      width: 20px;
      height: 20px;
      border: 1px solid var(--border);
      border-radius: 6px;
      font-size: 12px;
    }
  }
  svg {
    flex: none;
  }
  .tachyon {
    fill: var(--vendor-tachyon);
  }
  .ubiquiti {
    fill: var(--vendor-ubiquiti);
  }
  .cambium {
    fill: var(--vendor-cambium);
  }
</style>
