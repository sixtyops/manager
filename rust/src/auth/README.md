# Local authentication

Use the Manager origin for POST requests. Send the origin in `Origin` or send
a same-origin `Referer` if `Origin` is absent. Manager returns `403` if
neither header matches. By default, use the HTTP listener address as the
origin. Behind an HTTPS proxy, set `MANAGER_PUBLIC_ORIGIN` or the
`public_origin` TOML field to the external origin, such as
`https://manager.example.com`. The HTTPS origin adds `Secure` to the cookie.
Rate limits use the TCP peer address. A proxy shares one IP limit across
its clients.

| Action | HTTP call | Request and result |
| --- | --- | --- |
| Open setup | `GET /setup` | Returns the setup form or `302 /login` after setup. |
| Set the admin password | `POST /setup` | Send `new_password` and `confirm_password` as form fields or JSON. Returns `303 /login`. If setup is complete, forms receive `302 /login` and JSON receives `409`. |
| Open sign-in | `GET /login` | Returns the sign-in form or `302 /setup` before setup. |
| Sign in | `POST /login` | Send `username` and `password` as form fields or JSON. Returns `303 /` with the `session_id` cookie, or `401` for bad credentials. |
| Sign out | `POST /logout` | Send the session cookie. Manager revokes it, clears it, and returns `303 /login`. You can repeat this call. |
| Read your role | `GET /api/users/me` | Returns `username` and `role`. |
| List users | `GET /api/users` | Admin only. Returns `users` with each user's `id`, `username`, `role`, and `enabled` fields. |
| Create a user | `POST /api/users` | Admin only. Send `username`, `password`, and `role` as JSON. Returns `id`, `username`, and `role`, or `409` for a duplicate username. |

The first username is `admin`. Passwords require 12 characters and allow
up to 1024 bytes. A username uses 1 to 64 ASCII letters, digits, dots,
underscores, or hyphens. Usernames are case-insensitive. Roles are `admin`,
`operator`, and `viewer`. A protected call returns `401` without a valid
session or `403` if the current role lacks access. Sessions expire after
24 hours.

Setup allows 20 attempts per IP in five minutes. Sign-in allows 20 failures per
IP in five minutes. Ten failures for a username in 60 seconds lock that
username for 60 seconds. Manager returns `429` with `Retry-After` when a limit
applies. A successful sign-in clears the IP and username counters.

Migration 0002 creates `users`, `sessions`, and `audit_events`. Session
cookies use random values. SQLite stores the session digest and the expiry.
Audit events record setup, user creation, session creation, failed sign-in,
lockout, and revocation. Events include a server-generated request ID.
Timestamps use Unix seconds in UTC.
