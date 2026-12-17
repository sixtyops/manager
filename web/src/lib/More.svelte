<script>
  import Keys from './Keys.svelte';
  import Recovery from './Recovery.svelte';
  import Users from './Users.svelte';

  import Live from './Live.svelte';
  import Load from './Load.svelte';
  import Settings from './Settings.svelte';
  import Row from './Row.svelte';
  import { api, time } from './api';
  import { fleetExportUrl } from './snapshots';
  let { admin, user, route } = $props();
  let action = $state(''),
    username = $state(''),
    offset = $state(0),
    filter = $state('');
  function apply(e) {
    e.preventDefault();
    const params = new URLSearchParams();
    if (action.trim()) params.set('action', action.trim());
    if (username.trim()) params.set('username', username.trim());
    filter = params.toString();
    offset = 0;
  }
</script>

<div class="stack">
  {#if route === 'more'}
    {#if admin}
      <h2>Operations</h2>
      <div class="surface">
        <Row title="Users" sub="Accounts and roles" icon="config" to="users" />
        <Row title="Activity history" sub="Audit events and syslog" icon="monitor" to="audit" />
        <Row title="Backups" sub="Recovery status and snapshots" icon="backup" to="backups" />
      </div>
    {/if}
    <h2>Account</h2>
    <div class="surface">
      {#if admin}<Row title="Arming keys" sub="Hardware keys and passkeys" icon="lock" to="keys" />{/if}
      <Row
        title="System settings"
        sub="Temperature, access and notifications"
        icon="config"
        to="settings"
      />
    </div>
    <div class="card between">
      <span>{user.username}<small>{user.role}</small></span>
      <form method="post" action="/logout" data-sveltekit-reload>
        <button class="iris">Sign out</button>
      </form>
    </div>
  {:else if route === 'settings'}
    <Load load={() => api('settings')} label="system settings">
      {#snippet children(data, refresh)}
        <Settings initial={data.settings} {route} {refresh} {admin} />
      {/snippet}
    </Load>
  {:else if !admin}
    <p>Only administrators can access this screen.</p>
  {:else if route === 'keys'}
    <Keys {user} />
  {:else if route === 'users'}
    <Users {user} />
  {:else if route === 'audit'}
    <Load load={() => api('audit/verify')} label="audit verification">
      {#snippet children(check)}
        <div class="card stack">
          <b class:red={!check.verified}>
            {check.verified ? 'Manager writes verified' : 'Write verification failed'}
          </b>
          <p>Off-box syslog · {check.syslog_configured ? 'Configured' : 'Not configured'}</p>
          {#if check.legacy_unproven_grants}<p class="gold">Some older grants lack key proof.</p>{/if}
        </div>
      {/snippet}
    </Load>
    <form class="stack" onsubmit={apply}>
      <div class="pair">
        <label>Action<input bind:value={action} /></label><label>
          Username<input bind:value={username} />
        </label>
      </div>
      <button class="action">Filter events</button>
    </form>
    {#key filter + ':' + offset}
      <Live load={() => api('audit?limit=40&offset=' + offset + '&' + filter)} label="activity">
        {#snippet children(data, refresh)}
          <div class="between">
            <span>{data.total} events</span><button class="iris" onclick={refresh}>Refresh</button>
          </div>
          <div class="surface">
            {#each data.items as event}
              <div class="item">
                <b>{event.action}</b> · {event.result || 'Recorded'}<small>
                  {event.actor || 'Manager'} · {time(event.timestamp)}
                </small>
              </div>
            {:else}<p class="inset">No matching events. Check the filters.</p>{/each}
          </div>
          <div class="between">
            <button disabled={!offset} onclick={() => (offset -= 40)}>Previous</button><button
              disabled={offset + 40 >= data.total}
              onclick={() => (offset += 40)}
            >
              Next
            </button>
          </div>
        {/snippet}
      </Live>
    {/key}
  {:else if route === 'backups'}
    <section class="card stack">
      <h2>Device config backups</h2>
      <p>
        Download the latest scrubbed config for every device in one ZIP archive, organized by site and
        device.
      </p>
      <a class="action" href={fleetExportUrl()} download data-sveltekit-reload>
        Download fleet configs
      </a>
    </section>
    <Recovery />
  {/if}
</div>
