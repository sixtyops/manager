# Standards capability policy

## Drafts

**Key points.** Validate a standard's fields or a rendered template in memory. Then assess the effective and overridden values for each target.

**Detail**

`Draft::standard` takes the standards fields object. `Draft::template` takes an
object with a single `fields` property. Resolve template variables before
validation. Both entry points use the same field schema.

| Field | Value |
| --- | --- |
| `ntp`, `syslog` | One hostname or IP address |
| `timezone` | One IANA name (for example `America/Chicago`) or POSIX TZ string (1 to 64 ASCII characters) |
| `dns` | An array of 1 to 4 unique IP addresses |
| `client_isolation`, `https_only` | Boolean (`true` or `false`) |
| `channel` | A positive integer that fits in 16 bits |
| `snmp` | `{"secret":{"id":"reference","version":1}}` |
| `admin_radius`, `subscriber_radius` | An object with a `server` hostname or IP address and a `secret` reference |
| `accounts` | A nonempty array of objects with a unique `name`, a `kind`, and a `secret` reference |
| `association` | An object with a `mode` and an ordered list of distinct `access_points` |

A secret reference contains a nonempty `id` and a positive `version`. Preview
must check whether the exact secret store version is usable and redact references in
its response. For account passwords, capability assessment uses the
resolved version to check byte length and required character classes.
The caller supplies the password in a zeroizing buffer. Errors contain no
input values or references.

Association mode `locked` requires one AP. Use `roam_with_priority` for an
ordered list with at least one AP and `roam_with_prioritized_fallback` for
a list with at least two. Evidence covers each mode separately.

## Evidence and outcome

**Key points.** Use exact vendor, model, firmware, and apply method matches. Hold the target for missing evidence or unsupported intent.

**Detail**

Pass the effective draft and all values that scope resolution replaced for
the target to `assess`. Include values from intermediate scopes as well as
the broadest scope. The same capability rules apply to each value. Take the
highest field class and the method minimum across the assessment. Class order
is Safe, Brief CPE drop, Can break CPE link, and Unknown. Missing evidence or
a failed capability check returns Unknown with a gap. A narrower assignment
cannot clear an inherited hold or lower its class.

A matching profile with duplicate fields, association modes, or
password rules for the same account kind returns Unknown with `InvalidProfile`.
The shipped table is empty. Every real target stays Unknown with
`MissingProfile` until verified apply evidence from the Manager dev bench
supports adding a sanitized profile for that target. A read-only device export
alone does not establish the effect of an apply method. Tests use synthetic
profiles. Use the [configuration preview API](../../config_preview/README.md)
to validate a draft and see its impact.
