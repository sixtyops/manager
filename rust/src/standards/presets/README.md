# Association presets

**States.** `Preset -> rendered | unsupported | unknown`. A preview starts
from a validated preset and a target (vendor, model, firmware, role, apply
method). `rendered` means the vendor offers the mode and per-model evidence
proves it; `unsupported` means the vendor matrix or proven evidence rejects
it; `unknown` means evidence is missing. Unverified modes stay `unknown`.

**Write boundary.** Pure in-memory model, validation and preview diff only.
No migration, database, HTTP route, executor call or device write. Repeating
a preview changes no state and returns an equal result. A later apply must
recheck live state through the config preview and executor; this module never applies.

**Failure rules.** Validation errors are value-free (no AP names, secrets or
references in errors or gaps). Counts mirror the capability schema: locked needs one AP,
priority roaming at least one, prioritized fallback at least two, names
distinct. Vendor matrix: Tachyon offers locked and priority roaming;
Cambium offers locked and prioritized fallback; Wave offers locked only;
any other vendor offers nothing. Evidence is injected by the caller from
capability policy results (`evidence_from_assessment`); the shipped evidence
table is empty, so a real target without bench proof is `unknown`, never
rendered. Gaps are reported for the exact target model and firmware.
