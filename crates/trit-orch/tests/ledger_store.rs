//! effect ledger 持久化：符号链接/超大文件必须 fail closed。

mod support;

use trit_orch::{Ledger, LedgerStore};

fn temp(tag: &str) -> trit_test_support::TempDir {
    trit_test_support::TempDir::new(&format!("ledger-store-{tag}")).unwrap()
}

#[test]
fn save_then_load_round_trips() {
    let dir = temp("roundtrip");
    let path = dir.join("ledger.json");
    let store = LedgerStore::new(&path);
    let ledger = Ledger::new();
    store.save(&ledger).unwrap();
    let loaded = store.load().unwrap();
    assert_eq!(loaded.to_json(), ledger.to_json());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn load_rejects_oversized_file() {
    let dir = temp("oversized");
    let path = dir.join("ledger.json");
    std::fs::write(&path, "{}").unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(64 * 1024 * 1024 + 1).unwrap();
    drop(file);
    let error = match LedgerStore::new(&path).load() {
        Ok(_) => panic!("oversized ledger must be rejected"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("exceeds"), "{error}");
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(unix)]
#[test]
fn load_rejects_symlinked_ledger() {
    use std::os::unix::fs::symlink;
    let dir = temp("symlink");
    let target = dir.join("target.json");
    std::fs::write(&target, "{}").unwrap();
    let path = dir.join("ledger.json");
    symlink(&target, &path).unwrap();
    let error = match LedgerStore::new(&path).load() {
        Ok(_) => panic!("symlinked ledger must be rejected"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("symlink"), "{error}");
    let _ = std::fs::remove_dir_all(dir);
}
