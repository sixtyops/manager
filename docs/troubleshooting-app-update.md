# Troubleshoot app updates

## Symptom
In **Settings → Updates**, the update banner says this install uses manual app
updates. It shows numbered host steps and no **Update Now** button.

## What it means
This is expected when the manager is not running in the managed install shape.
One-click app updates require the same ingredients `scripts/install.sh`
creates: a mounted repo, Docker Compose on the host, and Docker socket access.
The behavior is based on install shape, not whether the host is Debian or
Ubuntu.

## What to do
- If you want one-click app updates, move to the managed install path from
  [docs/deployment.md](deployment.md): Debian 12 + `install.sh`.
- If you prefer an image-based or custom install, run the steps shown in the
  update banner on the host. That path is supported; it just does not
  self-apply from the UI.
