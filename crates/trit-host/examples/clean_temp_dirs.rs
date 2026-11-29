//! 清理测试/示例留下的临时目录（默认 `std::env::temp_dir()` 下的 `trit-*`）。
//!
//! 用法：
//!   cargo run -q -p trit-host --example clean_temp_dirs -- --dry-run
//!   cargo run -q -p trit-host --example clean_temp_dirs -- --older-than-hours 24
//!
//! 只删根目录的直接子项，不递归匹配、不跟随符号链接；输出一行 JSON 汇总。

use std::process::ExitCode;
use std::time::Duration;

use trit_host::temp_cleanup::{SweepOptions, sweep};

fn usage() -> ExitCode {
    eprintln!(
        "usage: clean_temp_dirs [--root <dir>] [--prefix <p>] \
         [--older-than-hours <h>] [--dry-run]\n\
         \n\
         --root              扫描根目录，默认 std::env::temp_dir()\n\
         --prefix            条目名前缀，默认 trit-\n\
         --older-than-hours  只删早于 N 小时（默认 24；0 表示不看时间）\n\
         --dry-run           只统计不删除"
    );
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let mut root = std::env::temp_dir();
    let mut prefix = "trit-".to_string();
    let mut older_than_hours: u64 = 24;
    let mut dry_run = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => match args.next() {
                Some(value) => root = value.into(),
                None => return usage(),
            },
            "--prefix" => match args.next() {
                Some(value) => prefix = value,
                None => return usage(),
            },
            "--older-than-hours" => match args.next().and_then(|value| value.parse().ok()) {
                Some(value) => older_than_hours = value,
                None => return usage(),
            },
            "--dry-run" => dry_run = true,
            "--help" | "-h" => return usage(),
            other => {
                eprintln!("unknown argument: {other}");
                return usage();
            }
        }
    }

    let older_than = if older_than_hours == 0 {
        None
    } else {
        Some(Duration::from_secs(older_than_hours.saturating_mul(3600)))
    };
    let options = SweepOptions::new(&root)
        .with_prefix(prefix.clone())
        .with_older_than(older_than)
        .with_dry_run(dry_run);

    match sweep(&options) {
        Ok(report) => {
            let mut value = report.to_json();
            value["root"] = serde_json::json!(root.display().to_string());
            value["prefix"] = serde_json::json!(prefix);
            value["dry_run"] = serde_json::json!(dry_run);
            match serde_json::to_string_pretty(&value) {
                Ok(text) => println!("{text}"),
                Err(error) => {
                    eprintln!("cannot encode report: {error}");
                    return ExitCode::from(1);
                }
            }
            if report.failed > 0 {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}
