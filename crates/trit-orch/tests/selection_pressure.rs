mod support;
use support::snapshot_rev7 as snapshot;
use support::task_priority_tokens as spec;

use trit_orch::{Limits, Plan, Resources, SelectionPressure};

#[test]
fn low_cache_hit_prefers_cheaper_tasks_within_the_same_priority() {
    let tasks = vec![spec("z-expensive", 5, 900), spec("a-cheap", 5, 50)];
    let snapshot = snapshot(&tasks);
    let plan = Plan::new(7, tasks).unwrap();
    let limits = Limits {
        workers: 1,
        capacity: Resources::new(10, 10),
        tokens: 10_000,
    };
    let normal = plan.select(&snapshot, &limits).unwrap();
    assert_eq!(normal.selected, ["z-expensive"]);
    let pressed = plan
        .select_with_pressure(&snapshot, &limits, SelectionPressure::LowCacheHit)
        .unwrap();
    assert_eq!(pressed.selected, ["a-cheap"]);
}
