# Local authentication

Manager serves HTTP on a loopback address only. For remote access, run a TLS
reverse proxy on the same host and forward to the Manager loopback address.
Set `MANAGER_PUBLIC_ORIGIN` or the `public_origin` TOML field to the external
HTTPS origin, such as `https://manager.example.com`. Manager sets the
`Secure` flag on the session cookie for this origin.

The proxy must replace any incoming `X-Forwarded-For` header with a single
client IP address. Manager requires this header for setup and sign-in in HTTPS
mode. Restrict access to the backend to trusted local processes. For direct
loopback HTTP, Manager uses the TCP peer address.

Use the Manager origin for POST requests. Send the origin in `Origin` or send
a same-origin `Referer` if `Origin` is absent. Manager returns `403` if
neither header matches. The HTTP listener address is the default origin.

| Action | HTTP call | Request and result |
| --- | --- | --- |
| Open setup | `GET /setup` | Returns the setup form or `302 /login` after setup. |
| Create the first admin | `POST /setup` | Send a named human `username`, `new_password`, and `confirm_password` as form fields or JSON. Returns `303 /login`. If setup is complete, forms receive `302 /login` and JSON receives `409`. |
| Open sign-in | `GET /login` | Returns the sign-in form or `302 /setup` before setup. |
| Sign in | `POST /login` | Send `username` and `password` as form fields or JSON. Returns `303 /` with the `session_id` cookie, or `401` for bad credentials. |
| Sign out | `POST /logout` | Send the session cookie. Manager revokes it, clears it, and returns `303 /login`. You can repeat this call. |
| Read your role | `GET /api/users/me` | Returns `username` and `role`. |
| List users | `GET /api/users` | Admin only. Returns `users` with each user's `id`, `username`, `role`, and `enabled` fields. Returns `oidc_admin_group_configured: false` for local authentication. |
| Create a user | `POST /api/users` | Admin only. Send `username`, `password`, and `role` as JSON. Returns `id`, `username`, and `role`, or `409` for a duplicate username. |

Production setup requires a named human username. Generic usernames (`admin`,
`administrator`, `root`, `operator`, `user`, `guest`, `service`, `agent`, `bot`,
`system`, `test`) are rejected by default unless `MANAGER_ALLOW_GENERIC_ADMIN_SETUP=1`
is set for local development or test harnesses (when set, omitting `username`
defaults to `admin`). `dev-bench` is also reserved unless
`MANAGER_ALLOW_DEV_BENCH_KEY` is enabled. In 2.0.0, passwords require at least 12
characters and allow up to 1024 bytes. A username uses 1 to 64 ASCII letters, digits, dots,
underscores, or hyphens. Usernames are case-insensitive. Roles are `admin`,
`operator`, and `viewer`. A protected call returns `401` without a valid
session or `403` if the current role lacks access. Sessions expire after
24 hours.

Setup allows 20 attempts per IP in five minutes. Sign-in allows 20 failures per
IP in five minutes. Ten failures for a username in 60 seconds lock that
username for 60 seconds. Manager returns `429` with `Retry-After` when a limit
applies. In-flight attempts count against both limits until they finish.
A successful sign-in clears failures that precede its attempt. Manager
commits the lockout audit event before it locks the username.

Migration 0002 creates `users`, `sessions`, and `audit_events`. Session
cookies use random values. SQLite stores the session digest and the expiry.
Successful sign-in deletes expired sessions and retains their audit events.
Use a dedicated database directory with mode `0700`. Manager creates the
database with mode `0600`. SQLite uses the same mode for its sidecar files.
Audit events record setup, user creation, session creation, failed sign-in,
lockout, and revocation. Events include a server-generated request ID.
Timestamps use Unix seconds in UTC.
