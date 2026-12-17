use serde::Serialize;

pub(crate) const MAX_WAVE_CONCURRENCY: usize = 16;
pub(crate) const LINEAR_CONCURRENCY_KEY: &str = "firmware_linear_concurrency";

pub(crate) fn parse_linear_limit(value: &str) -> Option<usize> {
    if value.starts_with('0') || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value
        .parse()
        .ok()
        .filter(|n| (1..=MAX_WAVE_CONCURRENCY).contains(n))
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(super) struct Estimate {
    requested: usize,
    effective: usize,
    reason: &'static str,
}

impl Estimate {
    pub(super) fn unavailable(requested: usize, reason: &'static str) -> Self {
        Self {
            requested,
            effective: 0,
            reason,
        }
    }

    pub(super) fn for_plan(
        requested: usize,
        ramp_ordinal: i64,
        approved_limit: Option<usize>,
        remaining: usize,
        ready_sites: usize,
    ) -> Self {
        let (limit, reason) = if ramp_ordinal < 2 {
            (1, "canary")
        } else if let Some(limit) =
            approved_limit.filter(|n| (1..=MAX_WAVE_CONCURRENCY).contains(n))
        {
            (limit, "approved_limit")
        } else {
            (1, "approval_required")
        };
        let (effective, reason) = [
            (limit, reason),
            (remaining, "eligible_devices"),
            (ready_sites, "ready_sites"),
            (requested.min(MAX_WAVE_CONCURRENCY), "requested_limit"),
        ]
        .into_iter()
        .fold((limit, reason), |lowest, bound| {
            if bound.0 < lowest.0 { bound } else { lowest }
        });
        Self {
            requested,
            effective,
            reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Estimate;

    #[test]
    fn post_soak_estimate_respects_each_bound() {
        for (requested, approved, eligible, sites, effective, reason) in [
            (4, Some(4), 5, 2, 2, "ready_sites"),
            (4, Some(3), 5, 5, 3, "approved_limit"),
            (4, Some(4), 1, 5, 1, "eligible_devices"),
            (3, Some(4), 5, 5, 3, "requested_limit"),
            (16, Some(16), 20, 20, 16, "approved_limit"),
            (4, Some(4), 5, 0, 0, "ready_sites"),
        ] {
            assert_eq!(
                Estimate::for_plan(requested, 2, approved, eligible, sites),
                Estimate {
                    requested,
                    effective,
                    reason
                }
            );
        }
    }

    #[test]
    fn canary_and_legacy_plans_cannot_inherit_a_larger_limit() {
        for (ordinal, approved, reason) in [
            (1, Some(16), "canary"),
            (2, None, "approval_required"),
            (2, Some(17), "approval_required"),
        ] {
            assert_eq!(
                Estimate::for_plan(16, ordinal, approved, 5, 2),
                Estimate {
                    requested: 16,
                    effective: 1,
                    reason
                }
            );
        }
    }
}
