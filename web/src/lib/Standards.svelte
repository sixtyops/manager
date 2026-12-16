<script>
  import { api, flatten, display } from './api';
  import Load from './Load.svelte';
  import ConfigJob from './ConfigJob.svelte';
  import Confirm from './Confirm.svelte';
  let { stopped, levels, close } = $props();
  let scope = $state('global:all'),
    field = $state('ntp'),
    value = $state(''),
    method = $state('read-modify-write'),
    draft = $state.raw(null),
    preview = $state.raw(null),
    job = $state.raw(null),
    requestId;
  let dialog,
    error = $state(''),
    notice = $state(''),
    pending = $state(false),
    custom = $state(false);
  function scopes(sites, groups) {
    const result = new Map([['global:all', 'Fleet']]);
    for (const site of sites) {
      result.set('site:' + site.id, 'Site · ' + site.name);
      for (const d of flatten(site)) {
        result.set('vendor:' + d.vendor, 'Vendor · ' + d.vendor);
        const vendor = d.vendor.replaceAll('%', '%25').replaceAll(':', '%3A');
        result.set('model:' + vendor + ':' + d.model, 'Model · ' + d.vendor + ' ' + d.model);
        if (['ap', 'cpe'].includes(d.role))
          result.set(d.role + ':' + d.id, d.role.toUpperCase() + ' · ' + d.ip);
      }
    }
    for (const group of groups) result.set('ap_group:' + group.id, 'AP group · ' + group.name);
    return [...result];
  }
  function reset() {
    draft = null;
    preview = null;
    job = null;
    notice = '';
    error = '';
  }
  function build() {
    const [level, ...rest] = scope.split(':');
    const standard = custom ? JSON.parse(value) : { [field]: value.trim() };
    if (
      !standard ||
      typeof standard !== 'object' ||
      Array.isArray(standard) ||
      !Object.keys(standard).length
    )
      throw Error('Enter a standard with at least one setting.');
    return { scope: { level, id: rest.join(':') }, apply_method: method, standard };
  }
  function edit(key, v) {
    reset();
    custom = !['ntp', 'syslog'].includes(key) || typeof v !== 'string';
    if (!custom) field = key;
    value = custom ? JSON.stringify({ [key]: v }) : v;
  }
  function save(view, refresh) {
    error = '';
    try {
      const { scope: target, standard } = build();
      const edits = Object.keys(standard).filter((k) => Object.hasOwn(view.assignments, k));
      if (edits.length && Object.keys(standard).length !== 1)
        throw Error('Edit one existing setting at a time.');
      const assignment = view.assignments[edits[0]];
      dialog.ask(
        assignment ? 'Edit standard?' : 'Create standard?',
        levels[target.level] +
          ' · ' +
          target.id +
          ' · ' +
          Object.keys(standard).join(', ') +
          '. Saving a standard does not apply it to radios.',
        'Save standard',
        async () => {
          if (assignment)
            await api(
              `standards/assignments/${assignment.id}`,
              { revision: assignment.revision, value: standard[edits[0]] },
              'PUT',
            );
          else await api('standards', { scope: target, fields: standard });
          reset();
          notice = 'Standard saved.';
          refresh();
        },
      );
    } catch (e) {
      error = e.message;
    }
  }
  async function inspect() {
    if (pending) return;
    pending = true;
    reset();
    try {
      draft = build();
      requestId = crypto.randomUUID();
      preview = await api('config-jobs/preview', draft);
    } catch (e) {
      error = e.message;
    } finally {
      pending = false;
    }
  }
  async function approve() {
    if (pending || stopped !== false || !eligible) return;
    pending = true;
    error = '';
    try {
      job = await api('config-jobs/approve', { draft, proof: preview.proof }, 'POST', {
        'Idempotency-Key': requestId,
      });
    } catch (e) {
      error = e.message;
    } finally {
      pending = false;
    }
  }
  let eligible = $derived(
    preview?.state === 'eligible' &&
      preview.change_class === 'Safe' &&
      preview.proof &&
      preview.targets.length > 0 &&
      !preview.targets.some((t) => t.held),
  );
</script>

<button class="iris" onclick={close}>‹ Back to config</button>
<Load load={() => Promise.all([api('topology'), api('standards/ap-groups')])} label="standard scopes">
  {#snippet children([topology, groups])}
    <label>
      Scope<select
        disabled={pending || !!job}
        bind:value={scope}
        onchange={() => {
          reset();
          value = '';
        }}
      >
        {#each scopes(topology.sites, groups) as [key, label]}<option value={key}>{label}</option>{/each}
      </select>
    </label>
    <Load load={() => api('standards?scope=' + encodeURIComponent(scope))} label="standards">
      {#snippet children(view, refresh)}
        <div class="surface">
          {#each Object.entries(view.fields) as [key, v]}
            <div class="item between">
              <span class="grow">{key}<small>{display(v)}</small></span>
              {#if !v?.redacted}<button
                  class="iris"
                  disabled={pending || !!job}
                  onclick={() => edit(key, v)}
                >
                  Edit {key}
                </button>{/if}
            </div>
          {:else}<p class="inset">No standards at this scope.</p>{/each}
        </div>
        <form
          class="card stack"
          onsubmit={(e) => {
            e.preventDefault();
            save(view, refresh);
          }}
        >
          <fieldset class="stack" disabled={pending || !!job} oninput={reset}>
            <label class="between">
              Custom settings<input
                type="checkbox"
                bind:checked={custom}
                onchange={() => (value = '')}
              />
            </label>
            {#if custom}
              <label>Settings JSON<textarea required rows="4" bind:value></textarea></label>
              <small>Use verified secret references. Never paste credentials.</small>
            {:else}
              <label>
                Setting<select bind:value={field} onchange={() => (value = '')}>
                  <option value="ntp">Time server (NTP)</option><option value="syslog">
                    Log server
                  </option>
                </select>
              </label>
              <label>Server address<input required bind:value /></label>
            {/if}
            <button disabled={!value.trim()} class="iris">Save standard</button>
            <label>
              Apply method<select bind:value={method}>
                <option value="read-modify-write">Read, modify and write</option><option value="live">
                  Live
                </option><option value="reboot">Reboot</option>
              </select>
            </label>
            <button type="button" disabled={!value.trim()} class="action" onclick={inspect}>
              Preview changes
            </button>
          </fieldset>
          {#if error}<p role="alert">{error}</p>{/if}
          {#if notice}<p aria-live="polite">{notice}</p>{/if}
        </form>
        {#if preview}
          <section class="card stack">
            <h2>{preview.change_class} · {preview.state}</h2>
            <p>Window · {preview.window?.state || 'Unknown'} {preview.window?.start_date || ''}</p>
            {#if preview.blast_radius}<p>Affected CPEs · {preview.blast_radius.cpe_count}</p>{/if}
            {#each preview.targets as t}<p>
                {t.vendor}
                {t.model} · {t.class} · {t.held ? 'Held' : 'Eligible'}
              </p>{:else}<p>No matching devices.</p>{/each}
            {#each preview.capability_gaps ?? [] as gap}<small>
                {gap.model} · {display(gap.reasons)}
              </small>{/each}
            {#if !job}
              {#if eligible}<button
                  class="action"
                  disabled={pending || stopped !== false}
                  onclick={approve}
                >
                  Approve preview
                </button>
              {:else}<p class="gold">
                  Manager needs an eligible, safe preview with proof before approval.
                </p>{/if}
            {/if}
          </section>
        {/if}
        {#if job}<ConfigJob {job} {stopped} />{/if}
      {/snippet}
    </Load>
  {/snippet}
</Load>
<Confirm bind:this={dialog} />
