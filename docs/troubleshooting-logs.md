# Collect Manager logs

Use these commands from the install directory, usually `/opt/sixtyops`.

Read the recent logs for the Manager, nginx, and certificate containers:

```bash
docker compose logs sixtyops-mgmt --tail=200
docker compose logs sixtyops-nginx --tail=200
docker compose logs sixtyops-certbot --tail=50
```

For a live tail, append `-f`. Errors are uppercased and include a Python
traceback when something blew up.
