<script>
  import { api, time, preview, count, go, clock } from './api';
  import { startLabel } from './work';
  import { grantFor } from './releases';
  import Live from './Live.svelte';
  import Arm from './Arm.svelte';
  let { stopped, expanded = false } = $props();
  const load = () => Promise.all([preview(), api('arming/grants'), api('arming/keys'), api('settings')]);
</script>

<Live {load} label="firmware plan" interval={10000}>
  {#snippet children([plan, grants, keys, settings], refresh)}
    {@const rollout = plan?.rollout}
    {@const tooEarly = plan?.window.cutoff_utc_ms > plan?.now_ms + 86400000}
    {@const grant = rollout && grantFor(grants, rollout)}
    {@const required = settings.settings['arming.require_hardware_key'] !== 'false'}
    {@const usable = keys.some((k) => !k.revoked_at && (!required || k.hardware_attested))}
    {@const eligible = plan?.groups
      .filter((g) => !g.blocked_reason)
      .reduce((n, g) => n + g.device_count, 0)}
    <section class="card stack">
      <div class="between">
        <h2>
          {!plan
            ? 'Check schedule'
            : !plan.window.enabled
              ? 'Schedule off'
              : stopped !== false
                ? 'Paused'
                : rollout?.status === 'held'
                  ? 'Held'
                  : rollout?.status === 'running'
                    ? 'Rollout in progress'
                    : rollout?.armed
                      ? 'Armed — ' + startLabel(plan.window, plan.now_ms)
                      : eligible
                        ? tooEarly
                          ? 'Upcoming window'
                          : 'Ready to arm'
                        : 'No eligible updates'}
        </h2>
        <button class="iris" onclick={refresh}>Refresh plan</button>
      </div>
      {#if plan?.window.enabled}
        <p>
          {new Date(plan.window.start_utc_ms).toLocaleDateString('en-US', {
            timeZone: plan.window.timezone,
            month: 'short',
            day: 'numeric',
          })}
          · {clock(plan.window.start_utc_ms, plan.window.timezone)} → {clock(
            plan.window.window_end_utc_ms,
            plan.window.timezone,
          )} · {plan.window.timezone}
        </p>
        <small>
          Last start before {clock(plan.window.cutoff_utc_ms, plan.window.timezone)} · {eligible
            ? plan.curve.planned
            : 0} of {count(eligible, 'eligible radio')} this window
        </small>
        {#if rollout}<p>Rollout {rollout.id} · {rollout.status}</p>
          {#if expanded}<small>Plan digest · {rollout.plan_digest}</small>{/if}
        {/if}
        {#if rollout?.armed && grant}<b>Grant expires {time(grant.expires_at)}</b>{/if}
        {#if stopped !== false}<p class="red">{stopped ? 'Global Stop active' : 'Stop state unknown'}</p>
        {:else if rollout?.status === 'held'}<button class="iris" onclick={() => go('progress')}>
            Inspect held rollout
          </button>
        {:else if !rollout?.armed && eligible}
          {#if tooEarly}<p>
              Arm within 24 hours of the cutoff. Return after {time(
                plan.window.cutoff_utc_ms - 86400000,
              )}.
            </p>
          {:else if usable}<Arm plan={rollout} preview={plan} {stopped} {refresh} />
          {:else}<button class="action" onclick={() => go('keys')}>Register an arming key</button>{/if}
        {/if}
      {:else}<button class="iris" onclick={() => go('timing')}>Set maintenance window</button>{/if}
      {#if !expanded}<button class="iris" onclick={() => go('review')}>Review plan →</button>{/if}
    </section>
    {#if expanded && plan}
      <div class="surface">
        {#each plan.groups as group}
          <div class="item">
            <b>
              {group.vendor}
              {group.model || group.family} · {count(group.device_count, 'device')} · {group.kind.toUpperCase()}
            </b>
            <small
              title={group.target_version
                ? 'Target version ' + group.target_version
                : 'No firmware target set'}
            >
              {group.running_version || 'Unknown'} → {group.target_version || 'No target'}
            </small>
            {#if group.canary}<p>First group · One device at a time</p>{/if}
            {#if !group.blocked_reason && plan.window.enabled}<small>
                {group.planned_count} this window
              </small>{/if}
            {#if group.blocked_reason}<p class="gold">{group.blocked_reason}</p>{/if}
          </div>
        {:else}<p class="inset">No devices need this update.</p>{/each}
      </div>
    {/if}
  {/snippet}
</Live>
