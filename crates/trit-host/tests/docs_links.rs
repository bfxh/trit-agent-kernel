//! 交接/索引文档的相对链接检查。
//!
//! 只检查入口文档：根 README、docs 地图、交接安全、前端契约与前端交接包。
//! 目标是防止整理文档时留下断链；外部 URL 与仓库外路径不在这里判定。

use std::path::{Path, PathBuf};

const ENTRY_DOCS: [&str; 5] = [
    "README.md",
    "HANDOFF-SAFETY.md",
    "docs/README.md",
    "docs/FRONTEND-CONTRACT.md",
    "docs/AGENT-TASKS/A-FRONTEND-HANDOFF.md",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn links(markdown: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut fenced = false;
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let mut rest = line;
        while let Some(start) = rest.find("](") {
            let after = &rest[start + 2..];
            let Some(end) = after.find(')') else {
                break;
            };
            let target = after[..end].trim();
            if !target.is_empty() {
                out.push(target.to_owned());
            }
            rest = &after[end + 1..];
        }
    }
    out
}

fn is_external(target: &str) -> bool {
    target.starts_with("http://")
        || target.starts_with("https://")
        || target.starts_with("mailto:")
        || target.starts_with('#')
}

#[test]
fn entry_documents_have_no_broken_relative_links() {
    let root = repo_root();
    let mut missing = Vec::new();
    for relative in ENTRY_DOCS {
        let path = root.join(relative);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        for target in links(&text) {
            if is_external(&target) {
                continue;
            }
            let target = target
                .split('#')
                .next()
                .unwrap_or("")
                .split('?')
                .next()
                .unwrap_or("");
            if target.is_empty() {
                continue;
            }
            let resolved = path.parent().expect("file has parent").join(target);
            let exists = if target.ends_with('/') {
                resolved.is_dir()
            } else {
                resolved.is_file() || resolved.is_dir()
            };
            if !exists {
                missing.push(format!("{relative} -> {target}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "broken relative links:\n{}",
        missing.join("\n")
    );
}
