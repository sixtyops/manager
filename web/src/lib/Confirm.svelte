<script>
  import { dismissOutside } from './dismiss';
  let { children } = $props();
  let dialog,
    action,
    title = $state(''),
    message = $state(''),
    accept = $state(''),
    busy = $state(false),
    error = $state(''),
    destructive = $state(false);
  export function ask(heading, detail, label, run, danger = false) {
    if (busy) return;
    title = heading;
    message = detail;
    accept = label;
    action = run;
    destructive = danger;
    error = '';
    dialog.showModal();
  }
  async function submit() {
    if (busy) return;
    busy = true;
    error = '';
    try {
      await action();
      dialog?.close();
    } catch (e) {
      error = e.message;
    } finally {
      busy = false;
    }
  }
</script>

<dialog
  use:dismissOutside
  bind:this={dialog}
  aria-label={title}
  oncancel={(e) => {
    if (busy) e.preventDefault();
  }}
>
  <div class="stack">
    <h2>{title}</h2>
    <p class="lines">{message}</p>
    {@render children?.()}
    {#if error}<p role="alert">{error}</p>{/if}
    {#if busy}<p role="status">Waiting for confirmation…</p>{/if}
    <div class="pair">
      <button disabled={busy} onclick={() => dialog.close()}>{error ? 'Close' : 'Back'}</button>
      <button class={destructive ? 'danger' : 'action'} disabled={busy || !!error} onclick={submit}>
        {accept}
      </button>
    </div>
  </div>
</dialog>
