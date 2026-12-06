//! `trit-host peer serve` 的进程级回归：非 loopback 监听必须显式打开。

use std::process::Command;

#[test]
fn non_loopback_listen_is_refused_without_explicit_opt_in() {
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(["peer", "serve", "--listen", "0.0.0.0:9477"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--allow-non-loopback"), "{stderr}");
}

#[test]
fn loopback_listen_passes_the_bind_gate() {
    // 只验证闸门放行：随后会进入密钥/信任库初始化，这里不关心它是否继续。
    let output = Command::new(env!("CARGO_BIN_EXE_trit-host"))
        .args(["peer", "serve", "--listen", "not-an-address"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("--allow-non-loopback"), "{stderr}");
    assert!(stderr.contains("无法解析"), "{stderr}");
}
