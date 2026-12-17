<script>
  import { preview } from './api';
  import Load from './Load.svelte';
  import { NIGHTLY_CAP, MIN_LIMIT, MAX_LIMIT, engineLimit, reasonText, validLimit } from './concurrency';
  import { presets } from './forecast';
  // `saved` is undefined when the settings API does not offer the Linear limit.
  let { curve, savedCurve, value = $bindable(), saved } = $props();
  let linear = $derived(curve === 'linear' && saved !== undefined);
  let unsaved = $derived(linear && validLimit(value) && value !== saved);
</script>

<section class="card stack" aria-label="Rollout concurrency">
  <h2>Concurrency</h2>
  {#if linear}
    <label>
      Linear concurrency limit (1–16)
      <input
        type="number"
        inputmode="numeric"
        step="1"
        min={MIN_LIMIT}
        max={MAX_LIMIT}
        required
        aria-describedby="concurrency-help"
        aria-invalid={!validLimit(value)}
        bind:value
      />
    </label>
    <small id="concurrency-help">
      A ceiling on radios updating at once. It never starts work by itself.
    </small>
    {#if !validLimit(value)}
      <p role="status" class="red">Enter a whole number from {MIN_LIMIT} to {MAX_LIMIT}.</p>
    {:else if unsaved}
      <small role="status">Not saved. The limits below show the saved setting.</small>
    {/if}
  {:else if curve === 'linear'}
    <p>One device at a time.</p>
  {/if}
  <Load load={preview} label="concurrency limits">
    {#snippet children(plan)}
      {@const engine = engineLimit(plan)}
      {#if curve !== savedCurve}
        <small>
          Save the {presets[curve] ?? curve} curve to see its limits. Updates keep the saved plan until then.
        </small>
      {:else if engine}
        {#if linear}
          <div class="between">Requested <b>{engine.requested}</b></div>
          <div class="between">Nightly cap <b>{NIGHTLY_CAP} radios</b></div>
        {/if}
        <div class="between">Effective limit <b>{engine.effective}</b></div>
        {#if engine.effective === 1}<small>One device at a time.</small>{/if}
        {#if reasonText(engine.reason)}<small>{reasonText(engine.reason)}</small>{/if}
        {#if linear && engine.requested > NIGHTLY_CAP}
          <small>
            A nightly batch stops at {NIGHTLY_CAP} radios, so a limit above {NIGHTLY_CAP} cannot enlarge it.
          </small>
        {/if}
        {#if curve !== 'linear'}
          <small>
            The engine sets this limit.
            {#if engine.effective === 1}
              {presets[curve]} stays serial until an approved plan permits more.
            {/if}
          </small>
        {/if}
      {:else if plan}
        <small>The engine reports no concurrency limit. Updates run one device at a time.</small>
      {:else}
        <small>The effective limit appears when a plan exists. Updates run one device at a time.</small>
      {/if}
    {/snippet}
  </Load>
</section>
