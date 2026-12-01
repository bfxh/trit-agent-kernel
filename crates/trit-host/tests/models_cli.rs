//! `trit-host models` 进程级回归：9 协议目录必须可列出，别名必须可解析。

use std::process::Command;

fn run(args: &[&str]) -> (bool, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .arg("models")
        .args(args)
        .output()
        .expect("spawn trit-host models");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn json_catalog_lists_nine_protocols() {
    let (ok, stdout, stderr) = run(&["--json"]);
    assert!(ok, "{stderr}");
    let models: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let entries = models.as_array().unwrap();
    assert_eq!(entries.len(), 9, "{stdout}");
    let protocols: Vec<_> = entries
        .iter()
        .map(|entry| entry["protocol"].as_str().unwrap())
        .collect();
    for expected in [
        "openai-chat",
        "deepseek-chat",
        "dashscope-chat",
        "openai-responses",
        "azure-openai",
        "bedrock-converse",
        "vertex-generate-content",
        "anthropic-messages",
        "gemini-generate-content",
    ] {
        assert!(
            protocols.contains(&expected),
            "missing {expected}: {protocols:?}"
        );
    }
    assert_eq!(entries[0]["modalities"][0], "text");
}

#[test]
fn provider_aliases_filter_to_one_entry() {
    for alias in [
        "bedrock",
        "vertex-ai",
        "responses",
        "azure",
        "gpt",
        "claude",
    ] {
        let (ok, stdout, stderr) = run(&["--json", "--provider", alias]);
        assert!(ok, "{alias}: {stderr}");
        let models: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(models.as_array().unwrap().len(), 1, "{alias}: {stdout}");
    }
}

#[test]
fn unknown_model_fails_closed() {
    let (ok, _stdout, stderr) = run(&["--json", "--provider", "bogus"]);
    assert!(!ok, "未知模型必须 fail closed");
    assert!(stderr.contains("unknown model"), "{stderr}");
    assert!(stderr.contains("provider.openai-chat"), "{stderr}");
}
