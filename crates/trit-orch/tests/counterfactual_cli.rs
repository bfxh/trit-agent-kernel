//! `trit-orch counterfactual` 的接线测试：stdin → stdout，只读，失败也要有 JSON。

use std::io::Write;
use std::process::{Command, Stdio};

fn run(input: &str) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_trit-orch"))
        .arg("counterfactual")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn trit-orch");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write input");
    let output = child.wait_with_output().expect("wait trit-orch");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

#[test]
fn empty_corpus_reports_a_deferral() {
    let (success, stdout) = run(r#"{"steps":[]}"#);
    assert!(success, "空语料是正常输入，不是错误：{stdout}");
    assert!(stdout.contains(r#""ok":true"#), "{stdout}");
    assert!(stdout.contains(r#""reason":"empty_corpus""#), "{stdout}");
}

#[test]
fn malformed_input_fails_closed_with_json() {
    let (success, stdout) = run("{");
    assert!(!success, "坏输入必须退出 1：{stdout}");
    assert!(stdout.contains(r#""ok":false"#), "{stdout}");
}
