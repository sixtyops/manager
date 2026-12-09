# Standards capability policy

## Drafts

**Key points.** Validate a standard's fields or a rendered template in memory. Then assess the effective fields for each target.

**Detail**

`Draft::standard` takes the B8a fields object. `Draft::template` takes an
object with a single `fields` property. Resolve template variables before
validation. Both entry points use the same field schema.

| Field | Value |
| --- | --- |
| `ntp`, `syslog` | One hostname or IP address |
| `channel` | A positive integer that fits in 16 bits |
| `snmp` | `{"secret":{"id":"reference","version":1}}` |
| `admin_radius`, `subscriber_radius` | An object with a `server` hostname or IP address and a `secret` reference |
| `accounts` | A nonempty array of objects with a unique `name`, a `kind`, and a `secret` reference |
| `association` | An object with a `mode` and an ordered list of distinct `access_points` |

A secret reference contains a nonempty `id` and a positive `version`. Preview
must check whether the exact B6 version is usable and redact references in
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

For classified fields, take the highest field class and the method minimum.
Class order is Safe, Brief CPE drop, Can break CPE link, and Unknown. The
assessment returns Unknown with a gap for each field that lacks evidence or
fails a capability check. Confirmed lack of support has its own gap. The same
capability rules apply to every scope. A narrower assignment can change a
value but has no way to edit the target's evidence, field class, or method
minimum.

Test profiles use synthetic values. The shipped table starts empty pending
verified apply evidence. A read-only device export alone does not establish
the effect of an apply method. The policy returns a class and gaps. Preview
and dispatch are later parts of [#1162](https://github.com/sixtyops/manager/issues/1162).
