<script>
  import { go, count } from './api';
  import { startLabel } from './work';
  let { work, now, stopped } = $props();
  const radio = $derived(work.current);
  const held = $derived(work.status === 'held');
  const armed = $derived(work.status === 'queued');
</script>

<section class="card stack work" class:held aria-label="Firmware work" aria-live="polite">
  <div class="between wrap">
    <h2>
      {#if held}Rollout {work.id} held
      {:else if armed}{stopped === false ? 'Armed — ' + startLabel(work, now) : 'Check Global Stop'}
      {:else}Rollout {work.id} · {radio?.phase === 'pending'
          ? 'Next radio'
          : radio?.phase || 'Running'}{/if}
    </h2>
    <b>
      {#if !armed && radio}{radio.position} of {work.total}{:else}{count(work.total, 'radio')}{/if}
    </b>
  </div>
  {#if held}<strong class="gold">{work.reason || 'Inspect the rollout before resuming.'}</strong>{/if}
  {#if radio && !armed}
    <div class="between wrap">
      <b>{radio.ip || 'Radio ' + radio.id} · {radio.model}</b>
      <span>{radio.from || 'Unknown'} → {radio.to}</span>
    </div>
    {#if !held}<progress aria-label="Verified radios" max={work.total} value={work.verified}
      ></progress>{/if}
  {:else if armed}
    <small>{work.window_key.split('@')[1] || 'UTC'}</small>
  {/if}
  <button class="iris" onclick={() => go('progress')}>Open Firmware →</button>
</section>
