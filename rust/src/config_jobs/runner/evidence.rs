use crate::config_jobs::{
    health::{Evidence, GateInput},
    runner::StageExecutor,
};

pub(super) async fn collect(
    executor: &dyn StageExecutor,
    job_id: i64,
    targets: &[i64],
    input: &GateInput,
    readback_verified: Option<bool>,
) -> Option<GateInput> {
    let expected_roster = readback_verified.and_then(|_| {
        input.evidence.iter().find_map(|evidence| match evidence {
            Evidence::CpeRoster(roster) => Some(roster.value.expected.clone()),
            _ => None,
        })
    });
    executor
        .observe(
            job_id,
            targets,
            input.stage_started_at_ms,
            expected_roster,
            readback_verified,
        )
        .await
}
