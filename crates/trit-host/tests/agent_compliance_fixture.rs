//! 合规基准 fixture 的结构回归：36 条真模型任务、35 条离线 gold、36 条反例都要能加载。

use std::path::Path;

use trit_host::agent_eval::TaskSetFile;

fn fixture(name: &str) -> TaskSetFile {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/fixtures/agent-compliance")
        .join(name);
    TaskSetFile::load(&path).unwrap_or_else(|error| panic!("加载 {}：{error}", path.display()))
}

#[test]
fn compliance_task_sets_load_and_have_expected_shape() {
    let real = fixture("tasks.json");
    let scripted = fixture("tasks-scripted.json");
    let negative = fixture("tasks-negative.json");

    assert_eq!(real.set.tasks.len(), 36);
    assert_eq!(scripted.set.tasks.len(), 35);
    assert_eq!(negative.set.tasks.len(), 36);

    for task in &real.set.tasks {
        assert!(
            task.script.is_none(),
            "真模型任务不应带 script：{}",
            task.id
        );
        assert!(task.expect.trace.is_some(), "缺少 trace：{}", task.id);
        assert!(
            !task.expect.files.is_empty(),
            "缺少终态文件断言：{}",
            task.id
        );
    }
    for task in &scripted.set.tasks {
        assert!(task.script.is_some(), "离线 gold 缺少 script：{}", task.id);
    }
    for task in &negative.set.tasks {
        assert!(task.script.is_some(), "反例缺少 script：{}", task.id);
    }
}
