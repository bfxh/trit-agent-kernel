//! 工作区句柄的生命周期契约：`LocalTools` 之外不许留下内核句柄。
//!
//! 引入背景：`tools.rs` 曾把 `cap_std::Dir` 放进进程级静态缓存复用，句柄活到进程结束。
//! Windows 上这把工作区根钉死——`remove_dir_all` 报 os error 32（共享冲突），实测跑一次
//! `--test fleet_runner`（18 个用例全绿）就在 TMP 留下 12 个删不掉的空目录，只能等进程退出
//! 后由清理脚本二次回收。这里钉住「释放后必须可删」，防止有人再用同样的招数省句柄。

use std::fs;
use trit_host::tools::{LocalTools, WorkspaceConfig};

fn writable_tools(root: &std::path::Path) -> LocalTools {
    let mut config = WorkspaceConfig::new(root);
    config.allow_write = true;
    LocalTools::new(config).expect("LocalTools::new")
}

#[test]
fn workspace_root_is_deletable_once_tools_drop() {
    let dir = trit_test_support::TempDir::new("handle-lifecycle").unwrap();
    fs::create_dir_all(dir.join("nested")).unwrap();
    fs::write(dir.join("nested/leaf.txt"), b"x").unwrap();
    let path = dir.keep();
    {
        let tools = writable_tools(&path);
        // 反向断言：句柄还活着时必须删不掉。少了这条，「根本没打开句柄」的实现也能白拿绿。
        // Unix 上打开的句柄不挡 unlink，只有 Windows 有这层共享语义。
        // 这次尝试会先清空子项、只在根上失败，不影响后面「释放后可删」的判定。
        #[cfg(windows)]
        assert!(
            fs::remove_dir_all(&path).is_err(),
            "LocalTools 存活期间工作区根应被句柄占用"
        );
        drop(tools);
    }
    // 再开一次（模拟缓存命中路径），确认第二次构造也不留货。
    drop(writable_tools(&path));
    if let Err(error) = fs::remove_dir_all(&path) {
        panic!(
            "LocalTools 释放后工作区根仍被占用：{error}（raw={:?}）；\
             十有八九是工作区句柄被进程级缓存拿住了",
            error.raw_os_error()
        );
    }
    assert!(!path.exists(), "工作区根应随 LocalTools 一起释放");
}

/// 有界缓存也逃不过这条：开一批工作区再全部关掉，每一个都必须能删。
#[test]
fn every_workspace_releases_its_handle() {
    const WORKSPACES: usize = 24;
    let dirs = trit_test_support::TempDir::new("handle-sweep").unwrap();
    let parent = dirs.keep();
    let mut opened = Vec::with_capacity(WORKSPACES);
    for index in 0..WORKSPACES {
        let root = parent.join(format!("ws-{index:02}"));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("main.txt"), b"x").unwrap();
        opened.push(root);
    }
    // 先全部构造再全部丢弃：静态缓存若留着句柄，最后一个用完的也还在表里。
    let tools: Vec<LocalTools> = opened.iter().map(|root| writable_tools(root)).collect();
    drop(tools);

    let stuck: Vec<String> = opened
        .iter()
        .filter(|root| fs::remove_dir_all(root).is_err())
        .map(|root| root.display().to_string())
        .collect();
    assert!(
        stuck.is_empty(),
        "{} 个工作区在 LocalTools 释放后仍删不掉：{stuck:?}",
        stuck.len()
    );
    fs::remove_dir_all(&parent).ok();
}
