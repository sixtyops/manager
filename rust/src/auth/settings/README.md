# Settings API

Use the session cookie for both calls. Send the Manager origin with a write.
Settings forms use the same PUT call.

| HTTP call | Access | Result |
| --- | --- | --- |
| `GET /api/settings` | Admin, operator, viewer | Returns `settings` as string values and `resolved_temperature_unit` as `c` or `f`. |
| `PUT /api/settings` | Admin | Send a JSON object of changed settings. Returns `{"success": true}`. |

Only keys listed for PUT in the [settings API contract](../../../../docs/api.md#put-apisettings)
can be read or written. Manager masks a stored Slack webhook URL. Omit this
field to keep it, or send an empty string to clear it. Manager uses
Fahrenheit when the temperature unit is unset or `auto`. Ramp minutes accept
a JSON array or its encoded string. The response uses an encoded string.
Set `timezone` to an IANA name or `auto`.

A request with no valid session returns 401. A write without admin access
or a matching origin returns 403. An invalid patch returns 400.
A database failure returns 503.

A patch that changes stored values commits one `settings.update` audit
event in the same SQLite transaction. The event records the username and a
server-generated request ID. It contains no settings values. After commit,
Manager emits a `settings.changed` trace event with the same request ID.
Repeating an identical patch succeeds without a new audit event. If a write
response is lost, read the settings before retrying.
