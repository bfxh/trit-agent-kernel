//! 技能目录发现（B7.9）。
//!
//! 从目录树里找 `SKILL.md`，把 YAML frontmatter 的受支持子集解析成 [`SkillSpec`]，
//! 构建 [`SkillIndex`]，并把名字冲突、被禁用、解析失败的文件记成诊断。
//!
//! 契约：
//!
//! - 只认文件名 `SKILL.md`（大小写不敏感），只读普通文件，不跟随符号链接；
//! - 扫描按路径升序注册，**先到先得**：后出现的同名技能记为 `shadowed`，不覆盖；
//! - frontmatter 必须首行 `---` 开始、`---` 闭合；缺失/未闭合是该文件的解析失败，
//!   不阻止其余文件继续扫描；
//! - 支持的 YAML 子集：`key: scalar`、`key:` + 缩进 `- item` 列表、`key: [a, b]`、
//!   `key: >` / `key: |` 折叠/字面块、单双引号、`true/false`；未知键忽略，缩进的
//!   嵌套映射整块跳过（不猜测语义）；
//! - `name` 缺省时用所在目录名，仍为空则失败；`trigger` 是 `triggers` 的单值别名；
//! - `disabled: true` 的技能不进索引，单独列在 `disabled`（`disable_reason` 可解释）；
//! - 正文作为 `prompt` 截断到 `max_prompt_chars`，截断状态记在 `prompt_truncated`；
//! - 这一层**不授予工具、不执行任何东西**，只产出清单与诊断。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::extensions::{SkillIndex, SkillSpec};

/// 默认向下扫描的目录层数。
pub const DEFAULT_MAX_DEPTH: usize = 4;
/// 默认正文截断长度（字符）。
pub const DEFAULT_MAX_PROMPT_CHARS: usize = 4096;
/// 单个 `SKILL.md` 的字节上限；超过直接判失败，避免超大文件把宿主 OOM 掉。
pub const MAX_SKILL_FILE_BYTES: u64 = 1024 * 1024;

/// 扫描参数。
#[derive(Debug, Clone)]
pub struct SkillScanOptions {
    pub max_depth: usize,
    pub max_prompt_chars: usize,
}

impl Default for SkillScanOptions {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_MAX_DEPTH,
            max_prompt_chars: DEFAULT_MAX_PROMPT_CHARS,
        }
    }
}

/// 一个进入索引的技能及其来源。
#[derive(Debug, Clone, Serialize)]
pub struct SkillSource {
    pub path: PathBuf,
    /// 正文是否因 `max_prompt_chars` 被截断。
    pub prompt_truncated: bool,
    #[serde(flatten)]
    pub spec: SkillSpec,
}

impl SkillSource {
    pub fn name(&self) -> &str {
        &self.spec.name
    }
}

/// 同名技能：保留先出现的，忽略后出现的。
#[derive(Debug, Clone, Serialize)]
pub struct ShadowedSkill {
    pub name: String,
    pub kept: PathBuf,
    pub ignored: PathBuf,
}

/// 被 frontmatter 显式禁用的技能。
#[derive(Debug, Clone, Serialize)]
pub struct DisabledSkill {
    pub name: String,
    pub path: PathBuf,
    pub reason: String,
}

/// 单个文件的解析失败。
#[derive(Debug, Clone, Serialize)]
pub struct SkillScanError {
    pub path: PathBuf,
    pub message: String,
}

/// 一次扫描的结果。
#[derive(Debug, Clone, Default)]
pub struct SkillScan {
    pub root: PathBuf,
    pub index: SkillIndex,
    pub sources: Vec<SkillSource>,
    pub shadowed: Vec<ShadowedSkill>,
    pub disabled: Vec<DisabledSkill>,
    pub errors: Vec<SkillScanError>,
}

impl SkillScan {
    /// 有任何诊断（shadowed / disabled / errors）。
    pub fn has_diagnostics(&self) -> bool {
        !self.shadowed.is_empty() || !self.disabled.is_empty() || !self.errors.is_empty()
    }
}

/// 解析后的单个技能文件。
#[derive(Debug, Clone)]
pub struct ParsedSkillFile {
    pub spec: SkillSpec,
    pub disabled: bool,
    pub disable_reason: String,
    pub prompt_truncated: bool,
}

/// 用默认参数扫描。
pub fn discover_skills(root: impl AsRef<Path>) -> SkillScan {
    discover_skills_with(root, &SkillScanOptions::default())
}

/// 扫描 `root` 下的 `SKILL.md`；单文件失败只进诊断，不中断扫描。
pub fn discover_skills_with(root: impl AsRef<Path>, options: &SkillScanOptions) -> SkillScan {
    let root = root.as_ref().to_path_buf();
    let mut files = Vec::new();
    collect_skill_files(&root, 0, options.max_depth, &mut files);
    files.sort();

    let mut scan = SkillScan {
        root,
        ..SkillScan::default()
    };
    let mut kept: BTreeMap<String, PathBuf> = BTreeMap::new();

    for path in files {
        match parse_skill_file(&path, options) {
            Ok(parsed) => {
                let name = parsed.spec.name.clone();
                if parsed.disabled {
                    scan.disabled.push(DisabledSkill {
                        name,
                        path,
                        reason: parsed.disable_reason,
                    });
                    continue;
                }
                if let Some(kept_path) = kept.get(&name) {
                    scan.shadowed.push(ShadowedSkill {
                        name,
                        kept: kept_path.clone(),
                        ignored: path,
                    });
                    continue;
                }
                match scan.index.register(parsed.spec.clone()) {
                    Ok(()) => {
                        kept.insert(name, path.clone());
                        scan.sources.push(SkillSource {
                            path,
                            prompt_truncated: parsed.prompt_truncated,
                            spec: parsed.spec,
                        });
                    }
                    Err(error) => scan.errors.push(SkillScanError {
                        path,
                        message: error.to_string(),
                    }),
                }
            }
            Err(message) => scan.errors.push(SkillScanError { path, message }),
        }
    }
    scan
}

/// 解析单个 `SKILL.md`。
pub fn parse_skill_file(
    path: &Path,
    options: &SkillScanOptions,
) -> Result<ParsedSkillFile, String> {
    // 先看元数据再读：`read_to_string` 没有大小上限，超大 SKILL.md 会直接 OOM。
    let metadata = fs::symlink_metadata(path).map_err(|error| format!("stat: {error}"))?;
    if crate::tools::is_reparse_point(&metadata) {
        return Err("拒绝重解析点（符号链接 / 目录联接）".to_owned());
    }
    if metadata.len() > MAX_SKILL_FILE_BYTES {
        return Err(format!(
            "文件 {} 字节，超过 {MAX_SKILL_FILE_BYTES} 字节上限",
            metadata.len()
        ));
    }
    let raw = fs::read_to_string(path).map_err(|error| format!("read: {error}"))?;
    let (frontmatter, body) = split_frontmatter(&raw)?;
    let fields = parse_fields(&frontmatter)?;

    let name = match field_scalar(&fields, &["name"]) {
        Some(value) if !value.trim().is_empty() => value.trim().to_owned(),
        Some(_) => return Err("frontmatter name is blank".to_owned()),
        None => directory_name(path),
    };
    if name.trim().is_empty() {
        return Err("skill name is blank (no frontmatter name and no directory name)".to_owned());
    }

    let description = field_scalar(&fields, &["description"]).unwrap_or_default();

    let triggers = field_scalar(&fields, &["trigger"])
        .map(|value| vec![value])
        .or_else(|| field_list(&fields, &["triggers"]))
        .unwrap_or_default();
    if triggers.iter().any(|trigger| trigger.trim().is_empty()) {
        return Err(format!("skill {name} has a blank trigger"));
    }

    let tools = field_list(&fields, &["tools"]).unwrap_or_default();
    let depends = field_list(&fields, &["depends", "requires"]).unwrap_or_default();

    let read_only = match field_scalar(&fields, &["read_only", "read-only"]) {
        Some(value) => parse_bool(&value).map_err(|error| format!("read_only: {error}"))?,
        None => false,
    };

    let disabled = match field_scalar(&fields, &["disabled"]) {
        Some(value) => parse_bool(&value).map_err(|error| format!("disabled: {error}"))?,
        None => false,
    };
    let disable_reason = field_scalar(&fields, &["disable_reason", "disabled_reason"])
        .unwrap_or_default()
        .trim()
        .to_owned();

    let body = body.trim();
    let prompt_chars = body.chars().count();
    let prompt_truncated = prompt_chars > options.max_prompt_chars;
    let prompt: String = body.chars().take(options.max_prompt_chars).collect();

    Ok(ParsedSkillFile {
        spec: SkillSpec {
            name,
            description: description.trim().to_owned(),
            triggers,
            tools,
            depends,
            read_only,
            prompt,
        },
        disabled,
        disable_reason,
        prompt_truncated,
    })
}

fn directory_name(path: &Path) -> String {
    path.parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn collect_skill_files(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<PathBuf>) {
    if depth > max_depth {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        // junction 的 `is_symlink()` 为假、`is_dir()` 为真：不拦就会把根外的
        // SKILL.md 正文当作技能 prompt 注入模型上下文。
        if entry
            .metadata()
            .map(|metadata| crate::tools::is_reparse_point(&metadata))
            .unwrap_or(true)
        {
            continue;
        }
        if file_type.is_dir() {
            if skip_dir(&name) {
                continue;
            }
            collect_skill_files(&entry.path(), depth + 1, max_depth, out);
        } else if file_type.is_file() && is_skill_file(&name) {
            out.push(entry.path());
        }
    }
}

fn skip_dir(name: &str) -> bool {
    name.starts_with('.') || name == "target" || name == "node_modules"
}

fn is_skill_file(name: &str) -> bool {
    name.eq_ignore_ascii_case("SKILL.md")
}

/// 拆出 frontmatter 行与正文。
fn split_frontmatter(raw: &str) -> Result<(Vec<String>, String), String> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut lines = raw.lines();
    let first = lines.next().ok_or_else(|| "file is empty".to_owned())?;
    if first.trim() != "---" {
        return Err("missing frontmatter: first line must be ---".to_owned());
    }
    let mut frontmatter = Vec::new();
    let mut closed = false;
    for line in lines.by_ref() {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        frontmatter.push(line.to_owned());
    }
    if !closed {
        return Err("frontmatter is not closed by ---".to_owned());
    }
    let body = lines.collect::<Vec<_>>().join("\n");
    Ok((frontmatter, body))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum YamlField {
    Scalar(String),
    List(Vec<String>),
    /// 缩进的嵌套结构：整块跳过，不做语义解释。
    Opaque,
}

fn parse_fields(lines: &[String]) -> Result<BTreeMap<String, YamlField>, String> {
    let mut fields = BTreeMap::new();
    let mut index = 0;
    while index < lines.len() {
        let raw = &lines[index];
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            index += 1;
            continue;
        }
        if is_indented(raw) {
            return Err(format!(
                "line {}: unexpected indentation without a key",
                index + 2
            ));
        }
        let (key, rest) = trimmed
            .split_once(':')
            .ok_or_else(|| format!("line {}: expected key: value", index + 2))?;
        let key = key.trim();
        if !valid_key(key) {
            return Err(format!("line {}: invalid key {key:?}", index + 2));
        }
        let (field, next) = parse_value(lines, index, rest.trim())?;
        fields.insert(key.to_ascii_lowercase(), field);
        index = next;
    }
    Ok(fields)
}

fn parse_value(
    lines: &[String],
    key_line: usize,
    rest: &str,
) -> Result<(YamlField, usize), String> {
    let line_no = key_line + 2;
    if rest.is_empty() {
        let mut next = key_line + 1;
        while next < lines.len()
            && (lines[next].trim().is_empty() || lines[next].trim().starts_with('#'))
        {
            next += 1;
        }
        if next >= lines.len() || !is_indented(&lines[next]) {
            return Ok((YamlField::Scalar(String::new()), next));
        }
        let first = lines[next].trim();
        if first == "-" || first.starts_with("- ") {
            return parse_list_block(lines, next);
        }
        // 缩进的嵌套映射：整块跳过。
        let mut end = next;
        while end < lines.len() && (lines[end].trim().is_empty() || is_indented(&lines[end])) {
            end += 1;
        }
        return Ok((YamlField::Opaque, end));
    }
    if rest == ">" || rest == "|" {
        return parse_text_block(lines, key_line + 1, rest == "|", line_no);
    }
    if rest.starts_with('[') {
        let inner = rest
            .strip_suffix(']')
            .ok_or_else(|| format!("line {line_no}: inline list is not closed by ]"))?;
        let inner = inner.strip_prefix('[').unwrap_or(inner);
        let items = split_inline_items(inner, line_no)?;
        return Ok((YamlField::List(items), key_line + 1));
    }
    Ok((
        YamlField::Scalar(unquote(rest).map_err(|error| format!("line {line_no}: {error}"))?),
        key_line + 1,
    ))
}

fn parse_list_block(lines: &[String], start: usize) -> Result<(YamlField, usize), String> {
    let mut items = Vec::new();
    let mut index = start;
    while index < lines.len() {
        let raw = &lines[index];
        if raw.trim().is_empty() || raw.trim().starts_with('#') {
            index += 1;
            continue;
        }
        if !is_indented(raw) {
            break;
        }
        let trimmed = raw.trim();
        let item = trimmed
            .strip_prefix("- ")
            .ok_or_else(|| format!("line {}: expected a list item", index + 2))?;
        items.push(unquote(item.trim()).map_err(|error| format!("line {}: {error}", index + 2))?);
        index += 1;
    }
    Ok((YamlField::List(items), index))
}

fn parse_text_block(
    lines: &[String],
    start: usize,
    literal: bool,
    line_no: usize,
) -> Result<(YamlField, usize), String> {
    let mut parts: Vec<String> = Vec::new();
    let mut index = start;
    while index < lines.len() {
        let raw = &lines[index];
        if raw.trim().is_empty() {
            index += 1;
            continue;
        }
        if !is_indented(raw) {
            break;
        }
        parts.push(raw.trim().to_owned());
        index += 1;
    }
    if parts.is_empty() {
        return Err(format!("line {line_no}: empty block scalar"));
    }
    let text = if literal {
        parts.join("\n")
    } else {
        parts.join(" ")
    };
    Ok((YamlField::Scalar(text), index))
}

fn split_inline_items(inner: &str, line_no: usize) -> Result<Vec<String>, String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in inner.chars() {
        match quote {
            Some(open) => {
                current.push(ch);
                if ch == open {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    current.push(ch);
                }
                ',' => {
                    items.push(std::mem::take(&mut current));
                }
                _ => current.push(ch),
            },
        }
    }
    if quote.is_some() {
        return Err(format!(
            "line {line_no}: inline list has an unterminated quote"
        ));
    }
    items.push(current);
    let mut out = Vec::new();
    for item in items {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        out.push(unquote(item).map_err(|error| format!("line {line_no}: {error}"))?);
    }
    Ok(out)
}

fn unquote(text: &str) -> Result<String, String> {
    let text = text.trim();
    if let Some(inner) = text.strip_prefix('"') {
        let inner = inner
            .strip_suffix('"')
            .ok_or_else(|| "unterminated double quote".to_owned())?;
        return Ok(inner.replace("\\\"", "\"").replace("\\\\", "\\"));
    }
    if let Some(inner) = text.strip_prefix('\'') {
        let inner = inner
            .strip_suffix('\'')
            .ok_or_else(|| "unterminated single quote".to_owned())?;
        return Ok(inner.replace("''", "'"));
    }
    Ok(text.to_owned())
}

fn parse_bool(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" => Ok(true),
        "false" | "no" | "0" => Ok(false),
        other => Err(format!("expected true or false, got {other:?}")),
    }
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn is_indented(line: &str) -> bool {
    line.len() != line.trim_start().len()
}

fn field_scalar(fields: &BTreeMap<String, YamlField>, keys: &[&str]) -> Option<String> {
    for key in keys {
        match fields.get(*key) {
            Some(YamlField::Scalar(value)) => return Some(value.clone()),
            Some(_) => return None,
            None => continue,
        }
    }
    None
}

fn field_list(fields: &BTreeMap<String, YamlField>, keys: &[&str]) -> Option<Vec<String>> {
    for key in keys {
        match fields.get(*key) {
            Some(YamlField::List(items)) => return Some(items.clone()),
            Some(YamlField::Scalar(value)) => {
                if value.trim().is_empty() {
                    return None;
                }
                return Some(vec![value.clone()]);
            }
            Some(YamlField::Opaque) | None => continue,
        }
    }
    None
}

/// 已选中的技能及其来源。
#[derive(Debug, Clone)]
pub struct SelectedSkill {
    pub spec: SkillSpec,
    pub path: PathBuf,
    pub prompt_truncated: bool,
}

/// 一次技能选择的结果：按依赖拓扑排序后的技能、合并工具白名单与只读标志。
#[derive(Debug, Clone)]
pub struct SkillPlan {
    pub skills: Vec<SelectedSkill>,
    pub tools: Vec<String>,
    /// 有技能显式写了 `tools: ["*"]`：工具白名单层因此不生效。
    ///
    /// 与「没有加载任何技能」都表现为空 `tools`，但两者必须可区分：
    /// 前者是技能主动要了完整工具面，后者是宿主根本没给技能。
    pub unrestricted: bool,
    /// 所有选中技能都是只读时才为 true；任一可写技能会把整体降为可写。
    pub read_only: bool,
}

impl SkillPlan {
    pub fn prompt_suffix(&self) -> String {
        let mut out = String::new();
        for skill in &self.skills {
            // 技能正文来自仓库文件，仓库在信任模型里可写：不加边界声明的话，一份被改过的
            // SKILL.md 就能靠「忽略系统提示词」把自己从数据升成指令。
            out.push_str(&crate::prompts::skill_boundary(
                &skill.spec.name,
                &skill.path.display().to_string(),
                skill.prompt_truncated,
            ));
            out.push_str(&skill.spec.prompt);
        }
        out
    }
}

/// 选择技能：显式名字优先；没有显式名字时按 objective 的触发词自动匹配。
/// 依赖递归展开，依赖先于调用者；重复名字去重；未知/循环依赖失败关闭。
pub fn plan_skills(
    scan: &SkillScan,
    requested: &[String],
    objective: &str,
) -> Result<SkillPlan, String> {
    let mut initial: Vec<String> = Vec::new();
    if requested.is_empty() {
        if objective.trim().is_empty() {
            return Err("automatic skill selection requires a non-empty task".to_owned());
        }
        initial.extend(
            scan.index
                .match_input(objective)
                .into_iter()
                .map(|skill| skill.name.clone()),
        );
        if initial.is_empty() {
            return Err(format!(
                "no skill trigger matched task under {}",
                scan.root.display()
            ));
        }
    } else {
        initial.extend(requested.iter().cloned());
    }

    let mut sources: BTreeMap<&str, &SkillSource> = BTreeMap::new();
    for source in &scan.sources {
        sources.insert(source.spec.name.as_str(), source);
    }

    let mut order: Vec<String> = Vec::new();
    let mut done: BTreeSet<String> = BTreeSet::new();
    let mut visiting: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<(String, bool)> = initial
        .into_iter()
        .rev()
        .map(|name| (name, false))
        .collect();
    while let Some((name, expanded)) = stack.pop() {
        if done.contains(&name) {
            continue;
        }
        let source = sources.get(name.as_str()).ok_or_else(|| {
            format!(
                "skill {name} not found under {} (scanned {})",
                scan.root.display(),
                scan.index.len()
            )
        })?;
        if expanded {
            visiting.remove(&name);
            done.insert(name.clone());
            order.push(name);
            continue;
        }
        if visiting.contains(&name) {
            return Err(format!("skill dependency cycle at {name}"));
        }
        visiting.insert(name.clone());
        stack.push((name.clone(), true));
        for dependency in source.spec.depends.iter().rev() {
            if visiting.contains(dependency) {
                return Err(format!("skill dependency cycle: {name} -> {dependency}"));
            }
            if !done.contains(dependency) {
                stack.push((dependency.clone(), false));
            }
        }
    }

    let mut tools = BTreeSet::new();
    let mut unrestricted = false;
    let mut read_only = true;
    let mut skills = Vec::new();
    for name in order {
        let source = sources
            .get(name.as_str())
            .ok_or_else(|| format!("skill {name} disappeared during selection"))?;
        if source.spec.prompt.trim().is_empty() {
            return Err(format!("skill {name} has an empty prompt"));
        }
        if source.spec.tools.is_empty() {
            return Err(format!(
                "skill {name} declares no tools; write tools: [\"*\"] to opt into the full \
                 tool set, or list the tools the skill actually needs"
            ));
        }
        // `*` is the only way to ask for an unrestricted tool set; an empty list is a
        // mistake, not a request to drop the whitelist layer.
        if source.spec.tools.iter().any(|tool| tool == "*") {
            unrestricted = true;
        }
        tools.extend(source.spec.tools.iter().cloned());
        read_only &= source.spec.read_only;
        skills.push(SelectedSkill {
            spec: source.spec.clone(),
            path: source.path.clone(),
            prompt_truncated: source.prompt_truncated,
        });
    }

    Ok(SkillPlan {
        skills,
        tools: if unrestricted {
            Vec::new()
        } else {
            tools.into_iter().collect()
        },
        unrestricted,
        read_only,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "trit-skills-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_skill(root: &Path, dir: &str, content: &str) -> PathBuf {
        let dir = root.join(dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SKILL.md");
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn parses_scalars_lists_and_body() {
        let root = temp_root("parse");
        write_skill(
            &root,
            "pdf",
            "---\nname: pdf\ndescription: 处理 PDF\ntriggers:\n  - pdf\n  - \"读 pdf\"\ntools: [read_file, search_code]\nread_only: yes\n---\n先读目录，再读正文。\n",
        );
        let scan = discover_skills(&root);
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        assert_eq!(scan.index.len(), 1);
        let spec = scan.index.get("pdf").unwrap();
        assert_eq!(spec.description, "处理 PDF");
        assert_eq!(spec.triggers, vec!["pdf", "读 pdf"]);
        assert_eq!(spec.tools, vec!["read_file", "search_code"]);
        assert!(spec.read_only);
        assert_eq!(spec.prompt, "先读目录，再读正文。");
        assert_eq!(
            scan.index
                .match_input("pdf 帮我读一下")
                .first()
                .unwrap()
                .name,
            "pdf"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn falls_back_to_directory_name_and_folded_description() {
        let root = temp_root("fallback");
        write_skill(
            &root,
            "release-notes",
            "---\ndescription: >\n  生成发布说明，\n  按模块分组。\n---\nbody\n",
        );
        let scan = discover_skills(&root);
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        let spec = scan.index.get("release-notes").unwrap();
        assert_eq!(spec.description, "生成发布说明， 按模块分组。");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn duplicate_names_shadow_the_later_path() {
        let root = temp_root("shadow");
        write_skill(&root, "a", "---\nname: same\ndescription: first\n---\n");
        write_skill(&root, "b", "---\nname: same\ndescription: second\n---\n");
        let scan = discover_skills(&root);
        assert_eq!(scan.index.len(), 1);
        assert_eq!(scan.sources.len(), 1);
        assert_eq!(scan.shadowed.len(), 1);
        assert_eq!(scan.sources[0].path, root.join("a").join("SKILL.md"));
        assert_eq!(scan.shadowed[0].kept, scan.sources[0].path);
        assert_eq!(scan.shadowed[0].ignored, root.join("b").join("SKILL.md"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn disabled_skills_are_reported_and_not_indexed() {
        let root = temp_root("disabled");
        write_skill(
            &root,
            "legacy",
            "---\nname: legacy\ndisabled: true\ndisable_reason: 等待新契约\n---\n",
        );
        let scan = discover_skills(&root);
        assert!(scan.index.is_empty());
        assert_eq!(scan.disabled.len(), 1);
        assert_eq!(scan.disabled[0].name, "legacy");
        assert_eq!(scan.disabled[0].reason, "等待新契约");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bad_file_is_collected_without_stopping_the_scan() {
        let root = temp_root("errors");
        write_skill(&root, "broken", "# 没有 frontmatter\n");
        write_skill(&root, "good", "---\nname: good\n---\n");
        let scan = discover_skills(&root);
        assert_eq!(scan.index.len(), 1);
        assert_eq!(scan.errors.len(), 1);
        assert!(
            scan.errors[0].message.contains("missing frontmatter"),
            "{:?}",
            scan.errors
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prompt_is_truncated_by_character_count() {
        let root = temp_root("truncate");
        write_skill(
            &root,
            "long",
            "---\nname: long\n---\n一二三四五六七八九十\n",
        );
        let scan = discover_skills_with(
            &root,
            &SkillScanOptions {
                max_depth: DEFAULT_MAX_DEPTH,
                max_prompt_chars: 3,
            },
        );
        let source = &scan.sources[0];
        assert_eq!(source.spec.prompt, "一二三");
        assert!(source.prompt_truncated);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nested_mappings_are_skipped_not_fatal() {
        let root = temp_root("nested");
        write_skill(
            &root,
            "meta",
            "---\nname: meta\nmetadata:\n  owner: team\n  tags:\n    - a\ndescription: ok\n---\n",
        );
        let scan = discover_skills(&root);
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        assert_eq!(scan.index.get("meta").unwrap().description, "ok");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hidden_and_build_directories_are_skipped() {
        let root = temp_root("skip");
        write_skill(&root, ".hidden", "---\nname: hidden\n---\n");
        write_skill(&root, "node_modules", "---\nname: dep\n---\n");
        write_skill(&root, "real", "---\nname: real\n---\n");
        let scan = discover_skills(&root);
        assert_eq!(scan.index.len(), 1);
        assert!(scan.index.get("real").is_some());
        let _ = fs::remove_dir_all(&root);
    }
}
