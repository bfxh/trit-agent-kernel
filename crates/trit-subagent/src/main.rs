//! `trit-subagent`：子 agent 独立发布物。
//!
//! 与 `trit-host subagent-run` 行为一致，但作为独立可执行文件分发，宿主不必
//! 依赖整个 `trit-host` 二进制：
//!
//! ```text
//! trit-subagent --workspace <dir> --script <proposals.json> [--max-steps N]
//! ```
//!
//! stdin 收一个 `SubagentRequest` 帧，stdout 回一个 `SubagentResponse` 帧。
//! 权限映射：`ReadOnly` → `ReadOnlyTools` + `allow_write = false`；
//! `ReadWrite` → `LocalTools` + `allow_write = true` + `write_roots` 的
//! `WriteClaim`。两种模式都强制 `profile.tools` 白名单；只有
//! `judgment.is_complete()` 为 true 时状态才是 `Completed`。

use std::error::Error;
use std::io::Read;
use std::path::PathBuf;

use trit_host::tools::{LocalTools, WorkspaceConfig};
use trit_host::{ReadOnlyTools, ToolExecutor, ToolWhitelist, WriteClaim, WriteGuard, wrap_claim};

fn main() {
    if let Err(error) = run() {
        eprintln!("trit-subagent: {error}");
        std::process::exit(2);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let mut workspace = PathBuf::from(".");
    let mut script: Option<PathBuf> = None;
    let mut max_steps = 20usize;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workspace" => workspace = PathBuf::from(next(&mut args, "--workspace")?),
            "--script" => script = Some(PathBuf::from(next(&mut args, "--script")?)),
            "--max-steps" => max_steps = next(&mut args, "--max-steps")?.parse()?,
            other => return Err(fail(format!("unknown argument: {other}"))),
        }
    }

    // 先读长度前缀、校验上限、再按长度读正文：整条 read_to_end 之后才判
    // MAX_FRAME_BYTES 等于没有上限，喂 GB 级数据即可 OOM。
    let mut stdin = std::io::stdin();
    let mut header = [0u8; 4];
    stdin.read_exact(&mut header)?;
    let len = u32::from_be_bytes(header) as usize;
    if len > trit_orch::MAX_FRAME_BYTES {
        return Err(fail(format!(
            "帧 {len} 超过 {}",
            trit_orch::MAX_FRAME_BYTES
        )));
    }
    let mut input = vec![0u8; 4 + len];
    input[..4].copy_from_slice(&header);
    stdin.read_exact(&mut input[4..])?;
    let request: trit_orch::SubagentRequest =
        trit_orch::decode_frame(&mut input)?.ok_or_else(|| fail("no request frame on stdin"))?;

    let mut config = WorkspaceConfig::new(&workspace);
    config.allow_write = request.profile.access == trit_orch::AccessMode::ReadWrite;
    let local = LocalTools::new(config)?;
    let tools: Box<dyn ToolExecutor> = if request.profile.access == trit_orch::AccessMode::ReadOnly
    {
        Box::new(ReadOnlyTools::new(local))
    } else {
        Box::new(local)
    };
    // profile 的工具白名单与 write_roots 必须在执行侧真正生效；只在元数据里
    // 校验会让独立二进制成为绕过宿主权限矩阵的旁路。
    let tools: Box<dyn ToolExecutor> =
        Box::new(ToolWhitelist::new(tools, request.profile.tools.clone()));
    let write_guard = if request.profile.access == trit_orch::AccessMode::ReadWrite {
        let claim = WriteClaim::new(
            &workspace,
            request
                .profile
                .write_roots
                .iter()
                .map(PathBuf::from)
                .collect(),
        )
        .map_err(|error| fail(format!("subagent write roots: {error}")))?;
        Some(WriteGuard {
            claim,
            lease: None,
            journal: None,
        })
    } else {
        None
    };
    let claim_for_host = write_guard.as_ref().map(|guard| guard.claim.clone());
    let tools = wrap_claim(tools, write_guard);

    let script_path = script.ok_or_else(|| fail("requires --script <proposals.json>"))?;
    trit_host::subagent_echo::run_scripted_subagent_echo_to_stdout(
        &request,
        &script_path,
        max_steps,
        &workspace,
        tools,
        claim_for_host,
    )?;
    Ok(())
}

fn next(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, Box<dyn Error>> {
    args.next()
        .ok_or_else(|| fail(format!("{flag} requires a value")))
}

fn fail(message: impl Into<String>) -> Box<dyn Error> {
    Box::new(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message.into(),
    ))
}
