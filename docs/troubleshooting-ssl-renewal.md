# SSL cert renewal failure

[Collect logs](troubleshooting-logs.md) before diagnosis.

## Symptom
Browsers warn about an expired certificate, or **Settings > HTTPS** shows
`needs_renewal: true` (cert is within 30 days of expiry —
`updater/ssl_manager.py:90`).

## Diagnose
1. Check the certbot container's recent renewal attempts:
   ```bash
   docker compose logs sixtyops-certbot --tail=50
   ```
   The container runs `certbot renew` every 12 hours
   (`docker-compose.standalone.yml`).
2. Probe a dry-run manually:
   ```bash
   docker exec sixtyops-certbot certbot renew --non-interactive --dry-run
   ```
3. **DNS misconfig**: certbot output contains `DNS problem` or `NXDOMAIN`
   (`updater/ssl_manager.py:302`). The A record for the configured domain
   isn't pointing at this host — usually a DNS change that didn't fully
   propagate, or a typo in the host setting.
4. **Rate limit**: certbot mentions "too many certificates already issued
   for ...". Let's Encrypt enforces 50 certs per registered domain per
   week. Hitting this usually means a renewal loop ran in error.

## Recover
- **DNS**: fix the A record on your DNS provider, wait for TTL, then
  force a renewal:
  ```bash
  docker exec sixtyops-certbot certbot renew --force-renewal
  ```
- **Rate limit**: wait the printed reset window. Do not loop retries —
  every failed attempt counts against the limit.
- The active cert lives at
  `/etc/letsencrypt/live/<domain>/fullchain.pem` inside the certbot
  container (`updater/ssl_manager.py:79`); nginx reloads automatically
  on successful renewal.
