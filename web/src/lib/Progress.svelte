<script>
  import { api, time, shortTime, go, VENDOR_LABEL } from './api';
  import { elapsed, historyRow, memberResult, holdReason, outcomes, targetGroups } from './history';
  import { grantFor } from './releases';
  import { tick } from 'svelte';
  import Live from './Live.svelte';
  import Confirm from './Confirm.svelte';
  import Icon from './Icon.svelte';
  import VendorMark from './VendorMark.svelte';
  import Arm from './Arm.svelte';
  let { stopped } = $props();
  const selected = Number(location.hash.split('/')[1]);
  let inspect = $state(selected || null),
    dialog,
    notice = $state('');
  let selectedDevice = $state(null);
  let expanded = $state({});
  const resumeKeys = new Map();
  const load = () => Promise.all([api('firmware/rollouts'), api('arming/grants')]);
  async function toggleDevice(event, id) {
    const row = event.currentTarget.closest('tr');
    selectedDevice = selectedDevice === id ? null : id;
    if (selectedDevice !== null) {
      await tick();
      if (row.getBoundingClientRect().bottom > (document.querySelector('nav')?.getBoundingClientRect().top ?? innerHeight)) {
        row.scrollIntoView({ block: 'start' });
      }
    }
  }

  function change(r, action, refresh) {
    const detail = {
      Step: 'Start the next eligible device. The first failure stops the queue.',
      Resume: 'Manager checks the failed device first. A failed window stays closed.',
      Cancel: 'Stop all remaining work permanently. Updated radios keep their firmware.',
    };
    dialog.ask(
      action + ' rollout ' + r.id + '?',
      detail[action],
      action + ' rollout',
      async () => {
        if (action === 'Step') await api(`firmware/rollouts/${r.id}/step`, {});
        if (action === 'Cancel') await api(`firmware/rollouts/${r.id}/cancel`, {});
        if (action === 'Resume') {
          if (!resumeKeys.has(r.id)) resumeKeys.set(r.id, crypto.randomUUID());
          await api(`firmware/rollouts/${r.id}/resume`, { resume_key: resumeKeys.get(r.id) });
          resumeKeys.delete(r.id);
        }
        notice = action + ' accepted for rollout ' + r.id + '.';
        await refresh();
      },
      action === 'Cancel',
    );
  }
</script>

{#if notice}<p aria-live="polite">{notice}</p>{/if}
<Live {load} label="rollouts" interval={6000}>
  {#snippet children([data, grants], refresh)}
    <div class="between">
      <h2>Recent rollouts</h2>
      <button
        class="iris refresh"
        aria-label="Refresh rollouts"
        title="Refresh rollouts"
        onclick={refresh}
      >
        <Icon name="refresh" />
      </button>
    </div>
    <div class="surface history">
      {#if data.rollouts.length}
        <div class="columns labels" aria-hidden="true">
          <span>Start</span><span>Target version</span><span>Status</span><span>Verified</span><span>
            Duration
          </span>
        </div>
      {/if}
      {#each data.rollouts.toSorted((a, b) => Number(b.id === selected) - Number(a.id === selected)) as r (r.id)}
        {@const active = ['held', 'running', 'queued'].includes(r.status)}
        {@const grant = grantFor(grants, r)}
        {@const row = historyRow(r, data.now_ms)}
        {@const open = inspect === r.id}
        {@const when = (r.scheduled ? r.start_utc_ms : r.first_attempt_at) || r.created_at}
        <section>
          <button
            class="columns summary"
            aria-expanded={open}
            onclick={() => {
              selectedDevice = null;
              expanded = {};
              inspect = open ? null : r.id;
            }}
          >
            <span title={'Rollout #' + r.id}>
              <b>{shortTime(when)}</b>
              <small>{r.scheduled ? 'Scheduled' : 'Manual'}</small>
            </span>
            <span class="target" title={'Rollout target: ' + row.target}>
              <b class="destination">
                <Icon name="target" /><span class="sr-only">Target version </span>{row.target}
              </b>
              <small>{row.family}</small>
            </span>
            <span
              class="state"
              title={r.status === 'cancelled'
                ? 'Rollout cancelled'
                : r.failed
                  ? r.failed + ' failed'
                  : row.cutoff
                    ? 'Window closed'
                    : grant && r.status === 'queued'
                      ? 'Armed for the maintenance window'
                      : 'Rollout: ' + row.label}
              class:verified={r.status === 'complete'}
              class:gold={!r.failed && (row.cutoff || r.status === 'held')}
              class:red={r.failed > 0}
            >
              {#if r.status === 'cancelled'}<Icon name="close" />Cancelled
              {:else if r.failed}<Icon name="warning" />{r.failed} failed
              {:else if row.cutoff}<Icon name="timing" />Cutoff
              {:else if grant && r.status === 'queued'}<Icon name="lock" />Armed
              {:else if r.status === 'complete'}<Icon name="verified" /><span>{row.label}</span>
              {:else}<Icon
                  name={r.status === 'held' ? 'hold' : r.status === 'running' ? 'progress' : 'timing'}
                /><span>{row.label}</span>{/if}
            </span>
            <span class="count" title={r.verified + ' of ' + r.total + ' devices verified'}>
              {r.verified} / {r.total}<span class="suffix">{' verified'}</span>
            </span>
            <span
              class="duration"
              title={row.duration ? 'Elapsed time: ' + row.duration : 'Duration unavailable'}
            >
              {#if row.duration}<Icon name="timing" />{/if}{row.duration || '—'}
            </span>
            <span class="arrow" title={open ? 'Hide rollout details' : 'Show rollout details'}>
              <Icon name="chev" />
            </span>
          </button>
          {#if open}
            <div class="detail">
              {#if row.cutoff}
                <p class="gold">
                  The window closed at {time(r.cutoff_utc_ms)}. {r.total - r.verified} unverified.
                </p>
              {:else if r.status === 'held'}
                <p class="gold">
                  {holdReason(r.held_reason) || 'Rollout held'}. Check the affected device before
                  resuming.
                </p>
              {/if}
              {#if active && grant}<p>Armed · Grant expires {time(grant.expires_at)}</p>{/if}
              <Live
                load={() => api(`firmware/rollouts/${r.id}?include_evidence=true`)}
                label="rollout details"
                interval={6000}
              >
                {#snippet children(full)}
                  {#if r.total !== r.verified && full.members.length > 1}<p>{outcomes(full)}</p>{/if}
                  {@const groups = targetGroups(full)}
                  {#each groups as group (group.key)}
                    {@const attention = group.failed > 0 || group.held > 0}
                    {@const complete = group.verified === group.members.length}
                    {@const key = group.key + ':' + attention}
                    {@const show = groups.length === 1 || (expanded[key] ?? attention)}
                    {#if groups.length > 1}
                      <button class="group" aria-expanded={show} onclick={() => (expanded[key] = !show)}>
                        <span>
                          {VENDOR_LABEL[group.vendor] || group.vendor}
                          {group.family}
                        </span>
                        <b class="destination" title={'Target version ' + group.target}>
                          <Icon name="target" /><span class="sr-only">Target </span>{group.target}
                        </b>
                        <span
                          class="tally"
                          title={outcomes(group)}
                          class:verified={complete}
                          class:red={group.failed > 0}
                          class:gold={group.held > 0 && !group.failed}
                        >
                          <Icon
                            name={complete
                              ? 'verified'
                              : group.failed
                                ? 'warning'
                                : group.held
                                  ? 'hold'
                                  : 'timing'}
                          />
                          {group.verified} / {group.members.length}<span class="sr-only">
                            {' verified'}
                          </span>
                        </span>
                        <span class="arrow" title={show ? 'Hide devices' : 'Show devices'}>
                          <Icon name="chev" />
                        </span>
                      </button>
                    {/if}
                    {#if show}
                      <table aria-label="Device results">
                        <thead>
                          <tr>
                            <th>Device</th><th>IP address</th><th>From</th><th>
                              <span class="destination" title="Target firmware version">
                                <Icon name="arrow" />Target
                              </span>
                            </th><th>Result</th><th>Time</th>
                          </tr>
                        </thead>
                        <tbody>
                          {#each group.members as m (m.device_id)}
                            {@const result = memberResult(m, full)}
                            {@const name = m.hostname || m.ip || 'Device ' + m.device_id}
                            {@const visible = selectedDevice === m.device_id}
                            <tr class="device-grid" class:visible class:affected={m.device_id === full.held_device_id}>
                              <th scope="row">
                                <span class="mark"><VendorMark vendor={group.vendor} /></span>
                                <span class="device-name" title={name}>{name}</span>
                                <small title={m.model}>
                                  {#if m.model}<span class="kind">{m.kind.toUpperCase()}</span>{m.model}
                                  {:else}{m.kind.toUpperCase()}{/if}
                                </small>
                                <button
                                  class="inspect"
                                  aria-label={'Update details for ' + name}
                                  aria-expanded={visible}
                                  onclick={(event) => toggleDevice(event, m.device_id)}
                                >
                                  <span class="arrow"><Icon name="chev" /></span>
                                </button>
                              </th>
                              <td class="ip"><span class="field">IP address</span>{m.ip || '—'}</td>
                              <td
                                class="previous"
                                title={m.starting_version
                                  ? 'Starting version ' + m.starting_version
                                  : 'Starting version unavailable'}
                              >
                                <span class="field">From</span>{m.starting_version || 'Unknown'}
                              </td>
                              <td class="to">
                                <b class="destination" title={'Target version ' + m.target_version}>
                                  <Icon name="arrow" /><span class="sr-only">
                                    Target
                                  </span>{m.target_version}
                                </b>
                              </td>
                              <td
                                class="result"
                                class:verified={m.status === 'succeeded'}
                                class:red={m.status === 'failed'}
                              >
                                {#if m.status === 'succeeded'}
                                  <span class="success" role="img" aria-label={result} title={result}>
                                    <Icon name="verified" /><span class="field">{result}</span>
                                  </span>
                                {:else}
                                  <span class="exception" title={result}>
                                    <Icon
                                      name={m.status === 'failed'
                                        ? 'warning'
                                        : m.status === 'in_flight'
                                          ? 'progress'
                                          : result === 'Held'
                                            ? 'hold'
                                            : 'timing'}
                                    />{result}
                                  </span>
                                {/if}
                                {#if m.outcome && m.status !== 'succeeded'}<small>
                                    {holdReason(m.outcome)}
                                  </small>{/if}
                              </td>
                              <td class="elapsed">
                                <span class="field">Time</span>{elapsed(m.attempt_started_at, m.attempt_ended_at) || '—'}
                              </td>
                            </tr>
                          {/each}
                        </tbody>
                      </table>
                    {/if}
                  {/each}
                  {#if r.scheduled && r.status === 'complete'}
                    <button class="iris review" onclick={() => go('review')}>Review next plan ›</button>
                  {/if}
                  <details>
                    <summary class="iris" title="Rollout timing and approval">
                      <Icon name="chev" />Timing and approval
                    </summary>
                    <dl>
                      <dt>Rollout</dt>
                      <dd>#{r.id}</dd>
                      <dt>{r.scheduled ? 'Window opens' : 'Manual rollout created'}</dt>
                      <dd>{time(r.scheduled ? r.start_utc_ms : r.created_at)}</dd>
                      {#if r.scheduled}<dt>Cutoff</dt>
                        <dd>{time(r.cutoff_utc_ms)}</dd>{/if}
                      {#each full.arming as approval}
                        <dt>Armed by {approval.username}</dt>
                        <dd>{time(approval.armed_at)}</dd>
                      {/each}
                      {#if r.first_attempt_at}<dt>First attempt</dt>
                        <dd>{time(r.first_attempt_at)}</dd>{/if}
                      {#if !active || r.status === 'held'}
                        <dt>
                          {r.status === 'complete'
                            ? 'Completed'
                            : r.status === 'held'
                              ? 'Held'
                              : 'Cancelled'}
                        </dt>
                        <dd>{time(r.updated_at)}</dd>
                      {/if}
                      <dt>Window key</dt>
                      <dd>{full.window_key}</dd>
                      <dt>Plan digest</dt>
                      <dd>{full.plan_digest}</dd>
                    </dl>
                  </details>
                  {#if active && !grant && !row.cutoff && r.status !== 'held'}<Arm
                      plan={{ ...full, now_ms: data.now_ms }}
                      {stopped}
                      {refresh}
                    />{/if}
                {/snippet}
              </Live>
              {#if active}
                <div class="between wrap">
                  {#if row.cutoff}
                    <button class="iris" onclick={() => go('review')}>Review next plan ›</button>
                  {:else if r.status === 'held'}
                    <button
                      class="iris"
                      disabled={stopped !== false}
                      onclick={() => change(r, 'Resume', refresh)}
                    >
                      Resume
                    </button>
                  {:else if !r.scheduled}
                    <button
                      class="iris"
                      disabled={stopped !== false || !grant}
                      onclick={() => change(r, 'Step', refresh)}
                    >
                      Step
                    </button>
                  {/if}
                  {#if active}<button class="red" onclick={() => change(r, 'Cancel', refresh)}>
                      Cancel rollout
                    </button>{/if}
                </div>
              {/if}
            </div>
          {/if}
        </section>
      {:else}<p class="inset">No firmware rollouts yet.</p>{/each}
    </div>
  {/snippet}
</Live>
<Confirm bind:this={dialog} />

<style>
  .kind::after {
    content: ' · ';
  }
  .inspect,
  .mark,
  .field {
    display: none;
  }
  .history {
    font-size: 14px;
  }
  .columns {
    display: grid;
    grid-template-columns: 1.3fr 1.15fr 1.25fr 0.65fr 0.7fr 16px;
    align-items: center;
    gap: 12px;
    padding: 10px 16px;
    width: 100%;
  }
  .labels,
  thead {
    color: var(--muted);
    font-size: 13px;
  }
  section,
  td,
  th {
    border-top: 1px solid var(--line);
  }
  .summary:hover,
  .summary[aria-expanded='true'] {
    background: var(--soft);
  }
  .refresh {
    width: 44px;
    text-align: center;
  }
  .history :global(.icon:not(.chev)) {
    width: 17px;
    height: 17px;
  }
  .destination,
  .state,
  .duration,
  .exception,
  .success {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .destination :global(svg) {
    color: var(--iris);
  }
  .destination {
    font-variant-numeric: tabular-nums;
  }
  .previous,
  .duration {
    color: var(--muted);
    font-weight: 400;
  }
  .state span:first-letter {
    text-transform: uppercase;
  }
  .verified {
    color: var(--success-text);
  }
  .arrow,
  summary {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  [aria-expanded='true'] .arrow,
  details[open] summary :global(svg) {
    transform: rotate(90deg);
  }
  .detail {
    padding: 0 16px 6px;
  }
  .group {
    display: grid;
    grid-template-columns: 1.3fr 1fr 0.6fr 16px;
    align-items: center;
    gap: 8px;
    width: 100%;
    padding-block: 8px;
    border-top: 1px solid var(--line);
  }
  .group:hover {
    background: var(--soft);
  }
  .tally {
    display: flex;
    align-items: center;
    gap: 6px;
    justify-content: flex-end;
  }
  .detail p {
    margin: 10px 0;
  }
  table {
    width: 100%;
    table-layout: fixed;
    border-collapse: collapse;
    text-align: left;
  }
  th,
  td {
    padding: 8px 8px 8px 0;
  }
  thead th {
    font-weight: 500;
    border: none;
    padding-block: 12px 6px;
  }
  th:first-child {
    width: 22%;
  }
  th:last-child,
  td:last-child {
    text-align: right;
    width: 10%;
    padding-right: 0;
  }
  th:nth-child(4) {
    width: 21%;
  }
  th:nth-child(5) {
    width: 14%;
  }
  .affected {
    background: var(--warning-bg);
  }
  details {
    border-top: 1px solid var(--line);
  }
  .review {
    float: right;
    margin-left: 10px;
  }
  dl {
    display: grid;
    grid-template-columns: minmax(90px, 25%) 1fr;
    gap: 6px 12px;
    margin: 0 0 12px;
  }
  dt {
    color: var(--muted);
  }
  dd {
    margin: 0;
  }
  .suffix {
    position: absolute;
    clip-path: inset(50%);
  }

  @media (max-width: 760px) {
    .columns,
    .group {
      grid-template-columns: minmax(0, 1fr) auto var(--device-action);
      gap: var(--device-gap) 0;
      padding: var(--device-inset) 0 var(--device-inset) var(--device-inset);
      font-size: var(--device-title);
      font-weight: 500;
      line-height: 20px;
    }
    .columns b,
    .group b,
    .destination {
      font-weight: 500;
    }
    .labels {
      display: none;
    }
    .detail {
      padding-inline: 0;
    }
    .detail > :is(p, details, .between, .review) {
      margin-inline: var(--device-inset);
    }
    .group .destination,
    .target {
      grid-area: 2/1;
      color: var(--muted);
    }
    .group .destination,
    .target,
    .count,
    .duration,
    .state,
    .tally {
      font-size: var(--device-meta);
    }
    .state {
      grid-area: 1/2;
    }
    .count {
      grid-area: 2/2;
    }
    .duration {
      grid-area: 3/2;
    }
    .target small {
      display: none;
    }
    .summary[aria-expanded='true'] .target small {
      display: block;
    }
    .arrow {
      justify-content: center;
    }
    .summary > span:first-child {
      display: contents;
    }
    .summary > span:first-child small {
      grid-area: 3/1;
    }
    .group .tally {
      grid-area: 1/2/3;
    }
    .arrow {
      grid-area: 1/3/4;
    }
    .group .arrow {
      grid-row: 1/3;
    }
    .state,
    .count,
    .duration {
      text-align: right;
      justify-content: flex-end;
    }
    .suffix {
      position: static;
      clip-path: none;
    }
    table,
    tbody {
      display: block;
    }
    thead {
      position: absolute;
      clip-path: inset(50%);
      width: 1px;
      overflow: hidden;
    }
    tbody tr {
      position: relative;
      border-top: 1px solid var(--line);
    }
    tbody th,
    tbody td {
      min-width: 0;
      border: 0;
      padding: 0;
      font-size: var(--device-meta);
      font-weight: 400;
    }
    tbody th:first-child {
      display: grid;
      grid-area: 1/1/3/3;
      grid-template-columns: subgrid;
      row-gap: var(--device-gap);
      padding-right: var(--device-inset);
      width: auto;
    }
    .mark {
      display: flex;
      grid-area: 1/1/3;
      align-items: center;
    }
    .device-name {
      grid-area: 1/2;
      font-size: var(--device-title);
      font-weight: 500;
    }
    tbody th small {
      grid-area: 2/2;
    }
    tr:not(.visible) :is(.device-name, th small) {
      text-overflow: ellipsis;
      white-space: nowrap;
      overflow: hidden;
    }
    .inspect {
      display: flex;
      position: absolute;
      inset: 0;
      justify-content: flex-end;
      align-items: center;
      width: 100%;
      height: calc(2 * var(--device-action));
    }
    .inspect .arrow {
      width: var(--device-action);
    }
    .result {
      grid-area: 1/3;
      padding-top: 20px;
      text-align: right;
    }
    .to {
      grid-area: 2/3;
      padding-bottom: 20px;
    }
    .exception,
    .success,
    .to .destination {
      justify-content: flex-end;
    }
    .field {
      display: inline;
    }
    .ip,
    .previous,
    td.elapsed {
      display: none;
      width: auto;
    }
    .visible :is(.ip, .previous, .elapsed) {
      display: flex;
      grid-column: 1/-1;
      justify-content: space-between;
      padding: 0 var(--device-inset) 8px 0;
      color: var(--ink);
      gap: var(--device-inset);
    }
    .visible td > .field {
      color: var(--muted);
    }
  }
  @media (max-width: 380px) {
    tr:not(.visible) .kind {
      display: none;
    }
    .kind::after {
      content: none;
    }
    .visible .kind {
      display: block;
    }
    .review {
      float: none;
    }
  }
</style>
