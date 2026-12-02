# Troubleshooting

This index keeps the issue numbers from the source guide, which described failure modes from the design-partner window.

Collect logs with the [log procedure](troubleshooting-logs.md). Then open the page for the symptom.

## 1. Device unreachable

An AP is offline or an update reports `unreachable`. See [device unreachable](troubleshooting-device-unreachable.md).

## 2. Update job hung

A job has no progress or the queue is held. See [update job recovery](troubleshooting-update-job.md).

## 4. SSL cert renewal failure

HTTPS reports an expired certificate or `needs_renewal`. See [SSL certificate renewal](troubleshooting-ssl-renewal.md).

## 5. Update panel shows steps instead of an Update Now button

Settings shows manual host steps. See [app update paths](troubleshooting-app-update.md).

## 7. App won't start after self-update (database error)

The Manager container restarts after an update. See [database error recovery](troubleshooting-app-update.md#database-error-after-self-update).

## Still stuck?

Email **support@sixtyops.net** with the action you tried, the relevant section and failed step, relevant container logs, and the Manager version from **Settings > About**.

<!-- TODO(#A2): confirm whether the self-update auth failure entry is still needed. -->
