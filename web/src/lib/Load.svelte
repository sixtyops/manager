<script>
  let { load, children, label } = $props();
  let revision = $state(0);
  const refresh = () => revision++;
  let result = $derived.by(() => {
    revision;
    return load();
  });
</script>

{#await result}
  <p role="status">Loading {label}…</p>
{:then data}
  {#key data}
    {@render children(data, refresh)}
  {/key}
{:catch error}
  <div role="alert" class="card stack">
    <span>Could not load {label}. {error.message}</span><button type="button" class="action" onclick={refresh}>
      Retry
    </button>
  </div>
{/await}
