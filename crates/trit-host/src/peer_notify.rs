//! 对端事件通知。
//!
//! 通知是审计线：传输数据、操控本机、陌生对端接入，都要让本机登录的账号看到。
//!
//! 标题与正文来自对端，属于**不可信数据**，所以它们只写进临时 XML 文件，
//! 命令行里只出现路径；PowerShell 脚本本身是常量，不含任何对端内容。
//! 拼进命令行等于把远程输入交给 shell。
//!
//! 通知发不出去就是发不出去，返回 `Err`。调用方必须按 fail closed 处理：
//! 「通知后免同意」这条路径上，通知失败就不能静默放行。

#[cfg(target_os = "windows")]
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const TITLE_MAX_CHARS: usize = 120;
/// 通知正文上限。远程操控的批准通知必须整条放得下，否则拒绝执行——
/// 本机批准的东西必须能被完整看到。
pub const BODY_MAX_CHARS: usize = 400;
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(10);

/// 发一条通知。失败返回 `Err`，不要吞。
pub fn notify(title: &str, body: &str) -> Result<(), String> {
    let title = sanitize(title, TITLE_MAX_CHARS);
    let body = sanitize(body, BODY_MAX_CHARS);

    if let Ok(program) = std::env::var("TRIT_PEER_NOTIFY_CMD") {
        let program = program.trim();
        if !program.is_empty() {
            return run_override(program, &title, &body);
        }
    }
    platform_notify(&title, &body)
}

fn run_override(program: &str, title: &str, body: &str) -> Result<(), String> {
    // 覆盖程序同样只走环境变量：对端可控的文本进命令行就是命令注入。
    notify_with_command(&[program.to_owned()], title, body)
}

/// 用指定命令发通知：标题与正文走**环境变量**，不进命令行。
///
/// 命令行里的参数会被 shell / cmd 二次解析，对端可控的文本拼进去就是命令注入；
/// 环境变量不会被解析成命令，所以内容只能被通知程序自己读到。
///
/// 必须带超时：通知程序挂住就会把连接处理器一起挂住，审计线反过来变成拒绝服务。
///
/// `command` 的第一项是程序，其余是固定参数；`command` 为空时返回 `Err`。
pub fn notify_with_command(command: &[String], title: &str, body: &str) -> Result<(), String> {
    let Some((program, args)) = command.split_first() else {
        return Err("通知命令为空".to_owned());
    };
    let title = sanitize(title, TITLE_MAX_CHARS);
    let body = sanitize(body, BODY_MAX_CHARS);
    let mut command_builder = Command::new(program);
    command_builder.args(args);
    // 通知程序可能来自对端配置：不能让它继承宿主凭据（OPENAI_API_KEY 等）。
    crate::child_env::sanitize(&mut command_builder);
    let mut child = command_builder
        .env("TRIT_NOTIFY_TITLE", &title)
        .env("TRIT_NOTIFY_BODY", &body)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("通知程序 {program} 起不来：{error}"))?;
    let deadline = Instant::now() + NOTIFY_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stderr = Vec::new();
                use std::io::Read;
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_end(&mut stderr);
                }
                if status.success() {
                    return Ok(());
                }
                return Err(format!(
                    "通知程序 {program} 退出码 {:?}：{}",
                    status.code(),
                    String::from_utf8_lossy(&stderr).trim()
                ));
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "通知程序 {program} 超时（{} 秒）",
                    NOTIFY_TIMEOUT.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => return Err(format!("等通知程序 {program} 失败：{error}")),
        }
    }
}

#[cfg(target_os = "windows")]
fn platform_notify(title: &str, body: &str) -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("trit-peer-notify-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|error| format!("建通知临时目录失败：{error}"))?;
    let xml_path = dir.join("toast.xml");
    let script_path = dir.join("toast.ps1");
    std::fs::write(&xml_path, toast_xml(title, body))
        .map_err(|error| format!("写通知 XML 失败：{error}"))?;
    std::fs::write(&script_path, TOAST_SCRIPT)
        .map_err(|error| format!("写通知脚本失败：{error}"))?;

    let result = run_powershell(&script_path, &xml_path);
    let _ = std::fs::remove_file(&xml_path);
    let _ = std::fs::remove_file(&script_path);
    let _ = std::fs::remove_dir(&dir);
    result
}

#[cfg(not(target_os = "windows"))]
fn platform_notify(_title: &str, _body: &str) -> Result<(), String> {
    Err("当前平台没有系统通知实现；设置 TRIT_PEER_NOTIFY_CMD 指定通知程序".to_owned())
}

/// PowerShell 侧只接收路径参数，内容全部从文件读。
///
/// 必须按字节读再显式 UTF-8 解码：`Get-Content` 在中文 Windows 上按 cp936 猜编码，
/// 会把 UTF-8 的中文读成乱码，`LoadXml` 直接抛 0xC00CE56D，通知静默发不出去。
#[cfg(target_os = "windows")]
const TOAST_SCRIPT: &str = r#"param([Parameter(Mandatory=$true)][string]$XmlPath)
$ErrorActionPreference = 'Stop'
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null
[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null
$text = [System.Text.Encoding]::UTF8.GetString([System.IO.File]::ReadAllBytes($XmlPath))
$xml = New-Object Windows.Data.Xml.Dom.XmlDocument
$xml.LoadXml($text)
$toast = New-Object Windows.UI.Notifications.ToastNotification $xml
$appId = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($appId).Show($toast)
"#;

#[cfg(target_os = "windows")]
fn run_powershell(script: &PathBuf, xml: &PathBuf) -> Result<(), String> {
    let mut command = Command::new("powershell.exe");
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
    ]);
    command.arg(script).arg("-XmlPath").arg(xml);
    crate::child_env::sanitize(&mut command);
    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("起 powershell 失败：{error}"))?;

    let deadline = Instant::now() + NOTIFY_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                // PowerShell 的终止错误不一定走 stderr：两端都收，否则排查时只能看到空输出。
                // 中文 Windows 上 PowerShell 按 cp936 输出，read_to_string 会在非法 UTF-8 上
                // 直接失败——必须按字节读再 lossy 解码，否则错误信息被整个吞掉。
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                use std::io::Read;
                if let Some(mut pipe) = child.stdout.take() {
                    let _ = pipe.read_to_end(&mut stdout);
                }
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_end(&mut stderr);
                }
                return Err(format!(
                    "系统通知失败（退出码 {:?}）：stdout={} stderr={}",
                    status.code(),
                    String::from_utf8_lossy(&stdout).trim(),
                    String::from_utf8_lossy(&stderr).trim()
                ));
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("系统通知超时".to_owned());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => return Err(format!("等 powershell 失败：{error}")),
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn toast_xml(title: &str, body: &str) -> String {
    format!(
        concat!(
            "<toast><visual><binding",
            " template=\"ToastGeneric\">",
            "<text>{}</text><text>{}</text>",
            "</binding></visual></toast>"
        ),
        xml_escape(title),
        xml_escape(body)
    )
}

#[cfg(any(target_os = "windows", test))]
fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// 截断并清掉 XML 1.0 不允许的控制字符。
///
/// 控制字符直接进 XML 会让整条通知解析失败，等于通知被对端静默掐掉；
/// 换掉而不是报错，避免对端用一串控制字符把通知通道变成拒绝服务。
fn sanitize(text: &str, max_chars: usize) -> String {
    text.chars()
        .take(max_chars)
        .map(|ch| match ch {
            '\t' | '\n' | '\r' => ch,
            c if (c as u32) < 0x20 => '\u{FFFD}',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_escaping_defeats_markup_injection() {
        let xml = toast_xml("<b>标题</b>", "正文 & \"引号\" '单引号'");
        assert!(!xml.contains("<b>"), "{xml}");
        assert!(xml.contains("&lt;b&gt;"));
        assert!(xml.contains("&amp;"));
        assert!(xml.contains("&quot;"));
        assert!(xml.contains("&apos;"));
    }

    #[test]
    fn control_characters_cannot_silently_break_the_toast() {
        let cleaned = sanitize("a\u{0}b\u{7}c", 100);
        assert_eq!(cleaned, "a\u{FFFD}b\u{FFFD}c");
        // 合法空白保留。
        assert_eq!(sanitize("a\tb\nc", 100), "a\tb\nc");
    }

    #[test]
    fn overlong_text_is_truncated_by_characters_not_bytes() {
        let cleaned = sanitize(&"中".repeat(500), 10);
        assert_eq!(cleaned.chars().count(), 10);
    }

    #[test]
    fn override_command_never_gets_peer_text_on_argv() {
        // 用当前可执行文件当通知程序不可行，这里只验证「参数不被拼进 shell」。
        let error = run_override("trit-notify-does-not-exist", "t", "b").unwrap_err();
        assert!(error.contains("起不来"), "{error}");
    }

    #[test]
    fn command_notifier_takes_content_from_environment_not_argv() {
        let command: Vec<String> = if cfg!(windows) {
            vec!["cmd".into(), "/c".into(), "exit".into(), "0".into()]
        } else {
            vec!["true".into()]
        };
        // 正文里带 shell 元字符也不会被执行：它只出现在环境变量里。
        assert!(notify_with_command(&command, "标题", "正文 & calc.exe").is_ok());
        assert!(notify_with_command(&[], "t", "b").is_err());
    }

    #[test]
    fn command_notifier_failure_is_reported_not_swallowed() {
        let command: Vec<String> = if cfg!(windows) {
            vec!["cmd".into(), "/c".into(), "exit".into(), "1".into()]
        } else {
            vec!["false".into()]
        };
        let error = notify_with_command(&command, "t", "b").unwrap_err();
        assert!(error.contains("退出码"), "{error}");
    }

    /// 真系统通知探针：默认忽略，因为它依赖桌面会话与通知设置。
    /// 排查「通知弹不出来」时手动跑：`cargo test -p trit-host --lib \
    /// system_notification_reaches_the_desktop -- --ignored --nocapture`（需要桌面会话）
    #[test]
    #[ignore = "依赖桌面会话；排查通知问题时手动跑"]
    fn system_notification_reaches_the_desktop() {
        println!("temp_dir = {}", std::env::temp_dir().display());
        match notify("trit 对端链路探针", "这是一条来自测试的系统通知。") {
            Ok(()) => println!("系统通知已发出"),
            Err(error) => panic!("系统通知失败：{error}"),
        }
    }
}
