<script>
  import Load from './Load.svelte';
  import Settings from './Settings.svelte';
  import Row from './Row.svelte';
  import { api, time } from './api';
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
    <a href="/" data-sveltekit-reload>Open current console →</a>
  {:else if route === 'settings'}
    <Load load={() => api('settings')} label="system settings">
      {#snippet children(data, refresh)}
        <Settings initial={data.settings} {route} {refresh} {admin} />
      {/snippet}
    </Load>
  {:else if !admin}
    <p>Only administrators can access this screen.</p>
  {:else if route === 'keys'}
    <Load load={() => Promise.all([api('arming/keys'), api('settings')])} label="arming keys">
      {#snippet children([data, settings])}
        {@const hardware = settings.settings['arming.require_hardware_key'] !== 'false'}
        <p>{hardware ? 'Hardware key required' : 'Passkeys allowed'}</p>
        <div class="surface">
          {#each data.keys ?? data as key}
            <div class="item">
              <b>{key.label}</b> · {key.hardware_attested ? 'Hardware key' : 'Passkey'}
              <small>
                {key.revoked_at
                  ? 'Revoked ' + time(key.revoked_at)
                  : !key.hardware_attested && hardware
                    ? 'Blocked by policy'
                    : 'Registered ' + time(key.registered_at)}
              </small>
            </div>
          {:else}<p class="inset">No keys registered. Register a key to arm work.</p>{/each}
        </div>
      {/snippet}
    </Load>
    <a href="/#arming">Register or revoke keys and arm work in current console →</a>
  {:else if route === 'audit'}
    <Load load={() => api('audit/verify')} label="audit verification">
      {#snippet children(check)}
        <div class="card stack">
          <b class:red={!check.verified}>
            {check.verified ? 'Manager writes verified' : 'Write verification failed'}
          </b>
          <p>Off-box syslog · {check.syslog_configured ? 'Configured' : 'Not configured'}</p>
          {#if !check.verified || check.legacy_unproven_grants}<a href="/#audit">
              Check audit evidence in current console →
            </a>{/if}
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
    <Load load={() => api('audit?limit=40&offset=' + offset + '&' + filter)} label="activity">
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
    </Load>
  {:else if route === 'backups'}
    <Load load={() => api('recovery/status')} label="backup recovery status">
      {#snippet children(data)}<div class="card">Backup password · {data.status}</div>{/snippet}
    </Load>
    <a href="/#fleet">Verify recovery and compare radio snapshots →</a>
    <a href="/#audit">Create an encrypted backup in current console →</a>
  {/if}
</div>
