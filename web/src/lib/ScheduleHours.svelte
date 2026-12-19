<script>
  import { dismissOutside } from './dismiss';
  import { tick } from 'svelte';
  import { scheduleHour } from './api';
  import Icon from './Icon.svelte';
  import GlassChoices from './GlassChoices.svelte';

  let { start = $bindable(), end = $bindable() } = $props();
  let dialog, wheel, opener;
  let field = $state('Start');
  let hour = $state(0);
  let period = $state(0);
  const hours = Array.from({ length: 12 }, (_, i) => (i || 12) + ':00');
  const duration = $derived(start === '' || end === '' ? 0 : (Number(end) - Number(start) + 24) % 24);

  function clamp(index) {
    return Math.max(0, Math.min(hours.length - 1, index));
  }

  function choose(index) {
    hour = clamp(index);
    wheel.scrollTop = hour * wheel.children[0].offsetHeight;
  }

  async function open(button, name, value) {
    opener = button;
    field = name;
    period = Number(value) >= 12 ? 12 : 0;
    await tick();
    // Nonmodal: keep the header Global Stop interactive while the picker is open.
    dialog.show();
    choose(Number(value) % 12);
    wheel.focus({ preventScroll: true });
  }

  function done() {
    const value = String(hour + period);
    if (field === 'Start') start = value;
    else end = value;
    dialog.close();
  }

  function keydown(event) {
    const steps = { ArrowUp: hour - 1, ArrowDown: hour + 1, Home: 0, End: 11 };
    if (Object.hasOwn(steps, event.key)) {
      event.preventDefault();
      choose(steps[event.key]);
    } else if (event.key === 'Enter') {
      event.preventDefault();
      done();
    }
  }
</script>

<div class="pair">
  {#each [['Start', start], ['End', end]] as [name, value]}
    <button
      type="button"
      class="hour-field"
      aria-haspopup="dialog"
      onclick={(event) => open(event.currentTarget, name, value)}
    >
      <span>{name}</span>
      <span class="hour-value" class:empty={value === ''}>
        <Icon name="timing" />
        {value === '' ? 'Set hour' : scheduleHour(value)}
      </span>
    </button>
  {/each}
</div>
{#if duration}
  <small class="window-duration">
    {duration}
    {duration === 1 ? 'hour' : 'hours'} local time{Number(end) < Number(start) ? ' · Ends next day' : ''}
  </small>
{/if}

<dialog
  use:dismissOutside
  class="hour-picker"
  bind:this={dialog}
  onclose={() => opener.focus({ preventScroll: true })}
  onkeydown={(event) => {
    if (event.key === 'Escape') {
      event.preventDefault();
      dialog.close();
    }
  }}
  aria-label="{field} time"
>
  <div class="stack">
    <div class="between">
      <button type="button" class="iris" onclick={() => dialog.close()}>Cancel</button>
      <h2>{field} time</h2>
      <button type="button" class="action" onclick={done}>Done</button>
    </div>
    <div class="hour-dial">
      <div class="hour-track">
        <div
          class="hour-wheel"
          bind:this={wheel}
          role="listbox"
          aria-label="Hour"
          aria-activedescendant="hour-{hour}"
          tabindex="0"
          onkeydown={keydown}
          onscroll={() => {
            if (dialog.open) hour = clamp(Math.round(wheel.scrollTop / wheel.children[0].offsetHeight));
          }}
        >
          {#each hours as text, index}
            <button
              type="button"
              role="option"
              id="hour-{index}"
              aria-selected={hour === index}
              tabindex="-1"
              onclick={() => {
                choose(index);
                wheel.focus({ preventScroll: true });
              }}
            >
              {text}
            </button>
          {/each}
        </div>
      </div>
      <GlassChoices
        label="Time of day"
        options={[
          [0, 'AM'],
          [12, 'PM'],
        ]}
        value={period}
        onchange={(value) => (period = value)}
      />
    </div>
    <b class="hour-preview" aria-live="polite">{scheduleHour(hour + period)}</b>
  </div>
</dialog>
