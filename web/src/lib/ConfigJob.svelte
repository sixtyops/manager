<script>
  import { api, time } from './api';
  import { grantFor } from './releases';
  import Arm from './Arm.svelte';
  import Confirm from './Confirm.svelte';
  import Live from './Live.svelte';
  let { job, stopped } = $props();
  let result = $state(''),
    dialog;
  function run() {
    dialog.ask(
      'Apply approved changes?',
      'Run config job ' +
        job.job_id +
        ' for window ' +
        job.window_key +
        '. Manager checks the grant and safety gates before applying changes.',
      'Apply changes',
      async () => {
        if (stopped !== false) throw Error('Check Global Stop.');
        const outcome = await api(`config-jobs/${job.job_id}/run`, {});
        result = outcome.state;
      },
    );
  }
</script>

<section class="card stack">
  <h2>Config job {job.job_id}</h2>
  <p>Window · {job.window_key}</p>
  <small>Plan digest · {job.plan_digest}</small>
  {#if result}<b>Job status · {result}</b>
  {:else if stopped !== false}<p class="red">Check Global Stop before arming or applying changes.</p>
  {:else}
    <Live load={() => api('arming/grants')} label="arming status">
      {#snippet children(grants, refresh)}
        {@const grant = grantFor(grants, job, 'config_job')}
        {#if grant}
          <p>Armed · Grant expires {time(grant.expires_at)}</p>
          <button class="action" onclick={run}>Run approved job</button>
        {:else}
          <Arm plan={job} {stopped} {refresh} label="Arm config job" />
        {/if}
      {/snippet}
    </Live>
  {/if}
</section>
<Confirm bind:this={dialog} />
