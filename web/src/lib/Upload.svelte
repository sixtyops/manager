<script>
  import { api, go, flatten } from './api';
  import { metadata } from './releases';
  import Confirm from './Confirm.svelte';
  let { admin, catalog, stopped } = $props();
  let file = $state(null),
    busy = $state(false),
    error = $state(''),
    result = $state(null),
    dialog;
  let artifacts = $state([]),
    devices = $state([]),
    opened = $state(false),
    fileInput;
  function choose(value) {
    if (busy) return;
    file = value;
    error = '';
    result = null;
  }
  async function reload() {
    const [data, topology] = await Promise.all([api('firmware/artifacts'), api('topology')]);
    artifacts = data.artifacts;
    devices = topology.sites.flatMap(flatten);
  }
  async function load() {
    if (busy) return;
    error = '';
    busy = true;
    try {
      await reload();
      opened = true;
    } catch (e) {
      error = e.message;
    } finally {
      busy = false;
    }
  }
  async function upload() {
    if (!file || busy) return;
    busy = true;
    error = '';
    try {
      if (!file.size || file.size > 500 * 1024 * 1024)
        throw Error('Select a nonempty image up to 500 MiB.');
      const bytes = new Uint8Array(await crypto.subtle.digest('SHA-256', await file.arrayBuffer()));
      const digest = Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
      const data = new FormData();
      data.set('file', file);
      data.set('sha256', digest);
      const saved = await api('upload-firmware', data);
      if (saved.sha256 !== digest)
        throw Error('The returned checksum did not match. Check uploads before retrying.');
      result = saved;
      file = null;
      fileInput.value = '';
      if (admin) {
        await reload();
        opened = true;
      }
    } catch (e) {
      error = e.message;
    } finally {
      busy = false;
    }
  }
  function approve(artifact, group) {
    const { devices: radios, ...fields } = group;
    dialog.ask(
      group.allow_downgrade ? 'Approve downgrade?' : 'Approve uploaded image?',
      artifact.filename +
        ' · ' +
        fields.model +
        ' · ' +
        fields.running_version +
        ' → ' +
        fields.target_version +
        '\nVerify the vendor checksum before approving.\nSHA-256 ' +
        artifact.sha256 +
        '\nApproval does not arm work.',
      group.allow_downgrade ? 'Approve downgrade' : 'Approve image',
      async () => {
        await api('firmware/approve', { ...fields, sha256: artifact.sha256 });
        await reload();
      },
      group.allow_downgrade,
    );
  }
  function manual(artifact, d, version) {
    dialog.ask(
      'Create manual rollout?',
      d.ip +
        ' · ' +
        d.model +
        ' → ' +
        version +
        '. Manual updates bypass Firmware Hold. This rollout needs separate arming and a manual step within one hour.',
      'Create manual rollout',
      async () => {
        if (stopped !== false) throw Error('Check Global Stop before continuing.');
        await api('firmware/rollouts', {
          sha256: artifact.sha256,
          device_ids: [d.id],
          ramp_ordinal: 1,
          scheduled: false,
          window_key: 'manual-' + crypto.randomUUID(),
          cutoff_utc_ms: Date.now() + 3600000,
        });
        go('progress');
      },
      true,
    );
  }
</script>

<section class="card stack">
  <h2>Upload firmware</h2>
  <label
    class="drop"
    ondragover={(e) => e.preventDefault()}
    ondrop={(e) => {
      e.preventDefault();
      fileInput.value = '';
      choose(e.dataTransfer.files[0]);
    }}
  >
    Drop a firmware file or choose one
    <input
      type="file"
      bind:this={fileInput}
      disabled={busy}
      onchange={(e) => choose(e.currentTarget.files[0])}
    />
    {#if file}<span>{file.name}</span>{/if}
  </label>
  <div class="between">
    <button class="action" disabled={!file || busy} onclick={upload}>
      {busy ? 'Working…' : 'Upload firmware'}
    </button>
    {#if admin}<button class="iris" disabled={busy} onclick={load}>View uploads</button>{/if}
  </div>
  {#if error}<p role="alert">{error}</p>{/if}
  {#if result}<p>Uploaded and verified · {result.filename}</p>{/if}
  {#if opened}
    {#each artifacts as artifact (artifact.sha256)}
      {@const info = metadata(artifact.filename, catalog.families, devices)}
      <details open={result?.sha256 === artifact.sha256}>
        <summary>{artifact.filename} ▾</summary>
        <small>SHA-256 · {artifact.sha256}</small>
        {#if info}
          <p>{info.family} · {info.target}</p>
          {#each info.groups as group}
            {@const approved = artifact.approvals.some(
              (a) =>
                a.model === group.model &&
                a.vendor === group.vendor &&
                a.running_version === group.running_version &&
                a.target_version === info.target,
            )}
            <div class="inset stack">
              <p>{group.model} · {group.running_version} → {info.target}</p>
              {#if approved}<b>Approved</b>
                {#each group.devices as d}<button
                    class="iris"
                    disabled={stopped !== false || !d.pinned}
                    onclick={() => manual(artifact, d, info.target)}
                  >
                    Manual rollout · {d.ip}
                  </button>{/each}
              {:else}<button class="iris" onclick={() => approve(artifact, group)}>
                  {group.allow_downgrade ? 'Review downgrade' : 'Review image'}
                </button>{/if}
            </div>
          {:else}<p>No matching radios with a different known version.</p>{/each}
        {:else}<p>
            Cannot identify the model family and version. Use the original vendor filename.
          </p>{/if}
      </details>
    {:else}<p>No uploaded images.</p>{/each}
  {/if}
</section>
<Confirm bind:this={dialog} />
