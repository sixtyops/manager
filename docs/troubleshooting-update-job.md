# Update job hung

[Collect logs](troubleshooting-logs.md) before diagnosis.

## Symptom
A job on the **Jobs** page is stuck in `running` with no progress for
more than ~10 minutes, or a gradual rollout banner shows `paused` with
no obvious reason.

## Diagnose
1. **Job status**. An `UpdateJob` lives in one of
   `pending / running / completed / failed / cancelled`
   (`updater/app.py:3855`). "Hung" means `running` with no log progress.
   Open the job's row to see the per-device step log; if the last entry
   is "Device not reachable" or "Waiting for reboot", a device has dropped
   offline after its update (which halts the job — halt-on-first-failure).
2. **Queue state**. Check `GET /api/scheduler/status` or the dashboard queue
   banner for the current device and its hold or stop reason. See the
   [scheduled queue guide](gradual-rollout.md).
3. **Maintenance window**. A queue that reaches its cutoff at the end of its
   window will defer until the next window opens — that looks like
   "stuck" but is correct behavior. Check the firmware schedule's configured
   maintenance window (days and time range) against the current time.

## Recover
- **Cancel a stuck job**: use the **Cancel** action on the Jobs page.
- **Resolve a firmware queue stop**: use the firmware window stop controls
  after you resolve the failed device. Check the stop details before allowing
  a later window to run.
- **Test new firmware before the fleet rolls**: the firmware is held until its
  Firmware Hold elapses or a device is confirmed working on it. To clear the hold
  sooner, manually update one device (the **Update Firmware** button skips the
  hold); once it reboots healthy and passes smoke tests, that firmware family's scheduled queue
  proceeds at the next window.
