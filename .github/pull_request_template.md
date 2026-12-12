<!--
PR RULE:
- PR Title (subject): concise summary of the prompt given to the agent.
- ## Prompt: paste the exact prompt given to the agent to generate this solution.
-->

## Prompt
<!-- Paste the exact prompt given to the agent to generate this solution. -->

## Issue
<!-- Link the issue or epic (e.g. Part of #1068 or Closes #NNN). -->

## Evidence
- Linter (`python3 scripts/lint_manager.py`):
- Tests / CI:

## Device test plan
<!-- Required for engine, driver, or safety-path changes; delete this section when none apply. Give the Bench line the exact head SHA, lane names, run IDs, and two read-backs. -->
- Bench: <exact head SHA>; lanes: <lane names>; run IDs: <run IDs>; two read-backs: <device status and firmware version>
- Canary: <site and result>
- Window: <maintenance window>
- Rollback: <trigger and rollback action>
- Rollout order: <serial CPE -> AP -> switch order and window>

## Data recovery plan
<!-- Keep this section for schema changes, data-only migrations, and changes to a migration path. Delete this section when none apply. -->
- Migration: <data change and migration check>
- Writes: <which actions write data and how to check them>
- Revert safety: <safe revert steps or recovery action>
- Downgrade: <downgrade steps and data check>

## Post-merge
<!-- List post-merge steps with owner and verification check, or write "None." -->
None.
