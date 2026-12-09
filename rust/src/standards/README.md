# Standards API

## Scope and state

**Key points.** An assignment sets one field at one scope. Removing it restores the next applicable value or leaves the field unmanaged.

**Detail**

The six levels, in increasing precedence, are `global`, `vendor`, `model`,
`site`, `ap`, and `cpe`. Use `all` for the global ID, the inventory name
for the vendor ID, and `vendor:model` for the model ID. Within the vendor
component of a model ID, encode `%` as `%25` and `:` as `%3A`.
For example, use `ACME%3AWest:X1` for vendor `ACME:West` and model `X1`.
Manager returns 400 for a model ID with a different encoding.
Use the inventory integer IDs as decimal strings for sites, APs, and CPEs.
A CPE uses its own vendor, model, and site and its parent AP's ID.
Manager reads inventory and assignments in one SQLite snapshot.
It resolves fields on demand. AP groups belong to part 2.

## Reads and writes

**Key points.** Sign in to read standards. Use an administrator session and the Manager origin for changes.

**Detail**

- `GET /api/standards?scope=site:12` reads explicit assignments for the
  selected scope. `scope=device:12` resolves a device. The response contains
  maps keyed by field: `fields`, `assignments` (ID and revision),
  `source_level`, `source_id`, and `revision`. An unmanaged field has no
  entry. An unknown device returns 404. URL-encode the full query value.
- `POST /api/standards` takes
  `{"scope":{"level":"site","id":"12"},"fields":{"ntp":"192.0.2.10"}}`.
  It returns the same maps for the submitted fields. A create returns 201.
  An identical retry returns 200 and the current revisions.
- `PUT /api/standards/assignments/{id}` takes `{"revision":1,"value":"192.0.2.11"}`.
  It returns 200 with the edited field and its new revision.
- `DELETE /api/standards/assignments/{id}` takes `{"revision":2}` and
  returns 204. Use the current revision from an explicit read.

Values support JSON types. For a secret, send
`{"secret":{"id":"reference-name","version":1}}` as the field value.
The exact B6 version must exist. Manager returns `{"redacted":true}` in
place of the reference. Device use and secret lifecycle checks belong to
the executor and secret store.

## Failure and retry

**Key points.** Each change and its audit event commit together. A request either commits all its changes or rolls them all back.

**Detail**

Manager validates references and revisions inside an immediate SQLite
transaction. A competing value, stale revision, or missing reference returns
409. After an uncertain response, read the explicit assignment and the
effective source before retrying.

Each changed field produces one `standard.saved` or `standard.removed`
audit row with the actor, UTC time, assignment ID, scope, field, and revision.
A rejected request or identical create produces no success row.
Events contain no values or secret references. These routes write Manager
metadata only.
