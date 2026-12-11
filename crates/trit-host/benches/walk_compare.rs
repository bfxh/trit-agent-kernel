//! 目录遍历口径对照：`ignore` 串行 vs 并行，以及"用 DirEntry 自带信息"vs"按路径重开一次"。
//!
//! 运行：
//!
//! ```text
//! cargo bench -p trit-host --bench walk_compare
//! TRIT_WALK_BENCH_ROOT=E:\tmp cargo bench -p trit-host --bench walk_compare
//! ```
//!
//! 默认在自己造的基准树上跑（`TRIT_WALK_ROOT` 可换真实大树，此时不清理）。
//! 每用例一行 JSON：预热 1 轮后取 `WALK_COMPARE_ROUNDS` 轮，报 `min_us` / `max_us` / `median_us`。
//! 保留 max 与 median 是有意的：同一段代码在压盘的机器上单轮实测可差 2-3 倍，
//! 只报最小值会把这种方差藏起来。
//!
//! 口径边界：这里只量**遍历 + 取 size/mtime**，不含内容解析；会话解析与缓存命中
//! 在 `--bench session_scan`。两半合起来才是 `scan_sessions_*` 的真实开销。
//!
//! 内置反证：所有模式必须数到同一批文件（文件数与总字节逐一对齐），对不上就直接判红。
//! 否则"某个实现更快"可能只是漏扫了东西。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, UNIX_EPOCH};

use ignore::{WalkBuilder, WalkState};
use serde_json::json;

const DIRS: usize = 240;
const FILES_PER_DIR: usize = 25;
const WALK_COMPARE_ROUNDS: usize = 5;

/// 用例名 + 遍历函数。别名是为了过 clippy 的 type_complexity。
type Case = (&'static str, fn(&Path) -> Tally);

/// 一次遍历的产出。三个数缺一不可：只比耗时会掩盖"漏掉符号链接/提前退出"这类口径差异。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Tally {
    files: usize,
    bytes: u64,
    newest_ms: u64,
}

impl Tally {
    fn add(&mut self, size: u64, modified_ms: u64) {
        self.files += 1;
        self.bytes += size;
        self.newest_ms = self.newest_ms.max(modified_ms);
    }
}

fn modified_ms(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64)
}

fn temp_tree() -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "trit-walk-bench-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("建基准树失败");
    for dir in 0..DIRS {
        let d = path.join(format!("d{dir:04}"));
        fs::create_dir_all(&d).expect("建目录失败");
        for file in 0..FILES_PER_DIR {
            // 长度带变化，避免"全部等长"让总字节看不出漏算。
            let body = "x".repeat(64 + ((dir * 7 + file * 13) % 512));
            fs::write(d.join(format!("f{file:03}.jsonl")), body).expect("写文件失败");
        }
    }
    path
}

/// 关掉忽略规则：本 bench 比的是遍历开销，不是过滤策略。仓库里的真实调用方
/// （`tools.rs`）开着 `git_ignore`，那部分开销差异不在这里衡量。
fn fair_builder(root: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .parents(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .follow_links(false);
    builder
}

/// 仓库现状：`search_code` / `glob` / 旧的 `trit_search` 都走这个串行入口。
fn walk_ignore_serial(root: &Path) -> Tally {
    let mut out = Tally::default();
    for entry in fair_builder(root).build().flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        if let Ok(md) = entry.metadata() {
            out.add(md.len(), modified_ms(&md));
        }
    }
    out
}

/// 同一个 walker 的并行入口；改动只在 `build()` → `build_parallel()`。
fn walk_ignore_parallel(root: &Path, threads: usize) -> Tally {
    let mut builder = fair_builder(root);
    builder.threads(threads);
    let acc = Arc::new(Mutex::new(Tally::default()));
    let shared = Arc::clone(&acc);
    builder.build_parallel().run(move || {
        let acc = Arc::clone(&shared);
        Box::new(move |res: Result<ignore::DirEntry, ignore::Error>| {
            let Ok(entry) = res else {
                return WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return WalkState::Continue;
            }
            if let Ok(md) = entry.metadata() {
                let mut guard = acc.lock().unwrap_or_else(|e| e.into_inner());
                guard.add(md.len(), modified_ms(&md));
            }
            WalkState::Continue
        })
    });
    *acc.lock().unwrap_or_else(|e| e.into_inner())
}

/// 标准库递归，只用 `DirEntry` 自带信息。Windows 上 `FindFirstFile` 枚举目录项时
/// 已经把 size 与 mtime 一并返回，所以这条路没有"按路径再开一次"。
fn walk_std_entry(root: &Path) -> Tally {
    let mut out = Tally::default();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                stack.push(entry.path());
                continue;
            }
            if let Ok(md) = entry.metadata() {
                out.add(md.len(), modified_ms(&md));
            }
        }
    }
    out
}

/// 反面写法：拿到路径后再 `fs::metadata(path)` 打开一次（`session_scan.rs` 里
/// `symlink_metadata(&path)` 就是这个形状）。注意它跟随符号链接，口径与其余不同，
/// 因此只与 `walk_std_entry` 比耗时，不参与一致性判定。
fn walk_std_reopen(root: &Path) -> Tally {
    let mut out = Tally::default();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(md) = fs::symlink_metadata(&path) else {
                continue;
            };
            if md.is_dir() {
                stack.push(path);
                continue;
            }
            out.add(md.len(), modified_ms(&md));
        }
    }
    out
}

fn report(case: &str, samples: &[u128], tally: &Tally) {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    println!(
        "{}",
        json!({
            "case": case,
            "rounds": sorted.len(),
            "min_us": sorted[0],
            "median_us": sorted[sorted.len() / 2],
            "max_us": sorted[sorted.len() - 1],
            "files": tally.files,
            "bytes": tally.bytes,
        })
    );
}

fn main() {
    let external = std::env::var("TRIT_WALK_BENCH_ROOT")
        .ok()
        .filter(|s| !s.is_empty() && Path::new(s).is_dir());
    let (root, owned) = match external {
        Some(p) => (PathBuf::from(p), false),
        None => (temp_tree(), true),
    };
    println!(
        "{}",
        json!({"root": root.display().to_string(), "synthetic": owned, "rounds": WALK_COMPARE_ROUNDS})
    );

    let cases: [Case; 6] = [
        ("ignore_serial", walk_ignore_serial),
        ("ignore_parallel_t4", |p| walk_ignore_parallel(p, 4)),
        ("ignore_parallel_t8", |p| walk_ignore_parallel(p, 8)),
        ("ignore_parallel_t16", |p| walk_ignore_parallel(p, 16)),
        ("std_dir_entry", walk_std_entry),
        ("std_path_reopen", walk_std_reopen),
    ];

    let mut failed = false;
    let mut baselines: Vec<(&str, Tally)> = Vec::new();
    for (case, run) in cases {
        // 预热一轮，同时留作口径基准。
        let first = run(&root);
        let mut samples = Vec::with_capacity(WALK_COMPARE_ROUNDS);
        for _ in 0..WALK_COMPARE_ROUNDS {
            let started = Instant::now();
            let tally = std::hint::black_box(run(&root));
            samples.push(started.elapsed().as_micros());
            if tally != first {
                eprintln!("{case}: 两轮结果不一致 {first:?} vs {tally:?}");
                failed = true;
            }
        }
        report(case, &samples, &first);
        baselines.push((case, first));
    }

    // 一致性：除 reopen 外，所有实现必须数到同一批文件。
    let base = baselines
        .iter()
        .find(|(name, _)| *name == "std_dir_entry")
        .map(|(_, t)| *t)
        .unwrap_or_default();
    for (name, tally) in &baselines {
        if *name == "std_path_reopen" {
            continue;
        }
        if tally.files != base.files || tally.bytes != base.bytes {
            eprintln!(
                "{name}: 与 std_dir_entry 口径不符 files={} vs {} bytes={} vs {}",
                tally.files, base.files, tally.bytes, base.bytes
            );
            failed = true;
        }
    }

    if owned {
        let _ = fs::remove_dir_all(&root);
    }
    if failed {
        return;
    }
    println!("遍历对照：通过");
}
