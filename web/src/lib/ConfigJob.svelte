<script>
  import { api, time } from './api';
  import { grantFor } from './releases';
  import Arm from './Arm.svelte';
  import Confirm from './Confirm.svelte';
  import Live from './Live.svelte';
  let { job, stopped } = $props();
  let dialog;
  function run(refresh) {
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
        try {
          await api(`config-jobs/${job.job_id}/run`, {});
        } catch (error) {
          const status = await refresh();
          if (!status?.hold_reason) throw error;
          return;
        }
        await refresh();
      },
    );
  }
</script>

<section class="card stack">
  <h2>Config job {job.job_id}</h2>
  <p>Window · {job.window_key}</p>
  <small>Plan digest · {job.plan_digest}</small>
  {#key job.job_id}
    <Live load={() => api(`config-jobs/${job.job_id}`)} label="job status">
      {#snippet children(status, refreshStatus)}
        <b>Job status · {status.state}</b>
        {#if status.hold_reason}
          <p class="red" role="status">{status.hold_reason}</p>
        {/if}
        {#if status.state === 'queued'}
          {#if stopped !== false}
            <p class="red">Check Global Stop before arming or applying changes.</p>
          {:else}
            <Live load={() => api('arming/grants')} label="arming status">
              {#snippet children(grants, refresh)}
                {@const grant = grantFor(grants, job, 'config_job')}
                {#if grant}
                  <p>Armed · Grant expires {time(grant.expires_at)}</p>
                  <button class="action" onclick={() => run(refreshStatus)}>Run approved job</button>
                {:else}
                  <Arm plan={job} {stopped} {refresh} label="Arm config job" />
                {/if}
              {/snippet}
            </Live>
          {/if}
        {/if}
      {/snippet}
    </Live>
  {/key}
</section>
<Confirm bind:this={dialog} />
