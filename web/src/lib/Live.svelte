<script>
  import { onMount } from 'svelte';
  let { load, label, children, fallback, interval = 15000 } = $props();
  let data = $state.raw(null),
    error = $state(''),
    sequence = 0;
  async function refresh() {
    const current = ++sequence;
    try {
      const value = await load();
      if (current === sequence) {
        data = value;
        error = '';
        return value;
      }
    } catch (e) {
      if (current === sequence) error = e.message;
    }
  }
  onMount(() => {
    refresh();
    const poll = () => {
      if (!document.hidden && !document.querySelector('dialog[open]')) refresh();
    };
    const timer = setInterval(poll, interval);
    document.addEventListener('visibilitychange', poll);
    return () => {
      sequence++;
      clearInterval(timer);
      document.removeEventListener('visibilitychange', poll);
    };
  });
</script>

{#if error}
  <div class="card stack" role="alert">
    Could not refresh {label}. {error}<button class="action" onclick={refresh}>Retry</button>
  </div>
  {@render fallback?.()}
{:else if data === null}
  <p role="status">Loading {label}…</p>
{:else}
  {@render children(data, refresh)}
{/if}
