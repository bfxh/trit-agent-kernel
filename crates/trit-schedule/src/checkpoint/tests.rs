use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::*;

#[cfg(test)]
mod protocol_tests {
    use super::*;
    use crate::{Progress, StepContext};

    struct Counter {
        done: usize,
        target: usize,
    }

    impl ResumableTask for Counter {
        fn step(&mut self, _ctx: &StepContext) -> Progress {
            self.done += 1;
            if self.done >= self.target {
                Progress::Done
            } else {
                Progress::Yield
            }
        }
    }

    impl CheckpointTask for Counter {
        fn save_state(&self) -> Result<Vec<u8>, CheckpointError> {
            Ok(self.done.to_le_bytes().to_vec())
        }
    }

    struct CounterRestorer {
        target: usize,
    }

    impl TaskRestorer for CounterRestorer {
        fn restore(
            &self,
            task_id: &str,
            state: &[u8],
        ) -> Result<Box<dyn CheckpointTask>, CheckpointError> {
            if task_id != "counter" {
                return Err(CheckpointError::UnknownTask(task_id.to_string()));
            }
            let bytes: [u8; 8] = state.try_into().map_err(|_| {
                CheckpointError::InvalidState(format!("期望 8 字节，得到 {}", state.len()))
            })?;
            Ok(Box::new(Counter {
                done: usize::from_le_bytes(bytes),
                target: self.target,
            }))
        }
    }

    #[test]
    fn checkpoint_round_trips_progress() {
        let ctx = StepContext {
            cancel: crate::CancelToken::new(),
        };
        let mut task = Counter {
            done: 0,
            target: 10,
        };
        for _ in 0..3 {
            assert_eq!(task.step(&ctx), Progress::Yield);
        }
        let checkpoint = save_checkpoint("counter", &task).unwrap();
        assert_eq!(checkpoint.version, CHECKPOINT_VERSION);
        assert_eq!(checkpoint.state, 3u64.to_le_bytes());
        let mut restored =
            restore_checkpoint(&CounterRestorer { target: 10 }, &checkpoint).unwrap();
        for _ in 3..9 {
            assert_eq!(restored.step(&ctx), Progress::Yield);
        }
        assert_eq!(restored.step(&ctx), Progress::Done);
    }

    #[test]
    fn store_overwrites_and_removes() {
        let mut store = CheckpointStore::new();
        assert!(store.is_empty());
        store.insert(Checkpoint::new("a", vec![1])).unwrap();
        store.insert(Checkpoint::new("a", vec![2])).unwrap();
        assert_eq!(store.len(), 1);
        assert_eq!(store.get("a").unwrap().state, vec![2]);
        assert!(store.remove("a").is_some());
        assert!(store.get("a").is_none());
    }

    #[test]
    fn rejects_unknown_version_and_unknown_task() {
        let mut store = CheckpointStore::new();
        let mut bad = Checkpoint::new("a", vec![]);
        bad.version = CHECKPOINT_VERSION + 1;
        assert!(matches!(
            store.insert(bad),
            Err(CheckpointError::UnsupportedVersion { .. })
        ));
        assert!(store.is_empty());
        assert!(matches!(
            store.restore(&CounterRestorer { target: 1 }, "missing"),
            Err(CheckpointError::UnknownTask(_))
        ));
        let mut bad_restore = Checkpoint::new("counter", 0u64.to_le_bytes().to_vec());
        bad_restore.version = CHECKPOINT_VERSION + 1;
        assert!(matches!(
            restore_checkpoint(&CounterRestorer { target: 1 }, &bad_restore),
            Err(CheckpointError::UnsupportedVersion { .. })
        ));
    }
}

#[cfg(test)]
mod checkpointed_task_tests {
    use super::*;
    use crate::{CancelToken, ResumableSpec, RuntimeConfig, run_resumable};

    struct Counter {
        done: usize,
        target: usize,
    }

    impl ResumableTask for Counter {
        fn step(&mut self, _ctx: &StepContext) -> Progress {
            self.done += 1;
            if self.done >= self.target {
                Progress::Done
            } else {
                Progress::Yield
            }
        }
    }

    impl CheckpointTask for Counter {
        fn save_state(&self) -> Result<Vec<u8>, CheckpointError> {
            Ok(self.done.to_le_bytes().to_vec())
        }
    }

    struct Restorer;

    impl TaskRestorer for Restorer {
        fn restore(
            &self,
            task_id: &str,
            state: &[u8],
        ) -> Result<Box<dyn CheckpointTask>, CheckpointError> {
            if task_id != "counter" {
                return Err(CheckpointError::UnknownTask(task_id.to_string()));
            }
            let bytes: [u8; 8] = state
                .try_into()
                .map_err(|_| CheckpointError::InvalidState("bad length".to_string()))?;
            Ok(Box::new(Counter {
                done: usize::from_le_bytes(bytes),
                target: 4,
            }))
        }
    }

    #[test]
    fn runtime_persists_each_step_and_can_restore() {
        let store = Arc::new(Mutex::new(CheckpointStore::new()));
        let wrapped = CheckpointedTask::new(
            "counter",
            Counter { done: 0, target: 4 },
            Arc::clone(&store),
        );
        let report = run_resumable(
            vec![ResumableSpec::new("counter", vec![], wrapped)],
            RuntimeConfig::new(1),
            CancelToken::new(),
        )
        .unwrap();
        assert_eq!(report.completed, vec!["counter"]);
        let stored = {
            let store = store.lock().unwrap();
            store.get("counter").cloned().unwrap()
        };
        assert_eq!(stored.state, 4u64.to_le_bytes());
        assert_eq!(stored.version, CHECKPOINT_VERSION);
        let task = {
            let store = store.lock().unwrap();
            store.restore(&Restorer, "counter").unwrap()
        };
        assert_eq!(task.save_state().unwrap(), 4u64.to_le_bytes());
    }
}

#[cfg(test)]
mod file_store_tests {
    use super::*;

    fn temp_root() -> trit_test_support::TempDir {
        trit_test_support::TempDir::new("checkpoints").unwrap()
    }

    fn cleanup(root: &Path) {
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn file_store_round_trips_versions_and_escapes_ids() {
        let root = temp_root();
        let store = FileCheckpointStore::new(root.path());
        let id = "../任务/a";
        let first = store.save(&Checkpoint::new(id, vec![1])).unwrap();
        let second = store.save(&Checkpoint::new(id, vec![2])).unwrap();
        assert_eq!((first, second), (1, 2));
        assert_eq!(store.load(id).unwrap().unwrap().state, vec![2]);
        assert_eq!(store.len().unwrap(), 1);
        assert!(!store.task_dir(id).to_string_lossy().contains(".."));
        assert!(store.task_dir(id).starts_with(store.version_dir()));
        cleanup(&root);
    }

    #[test]
    fn file_store_prunes_and_removes() {
        let root = temp_root();
        let store = FileCheckpointStore::new(root.path());
        for state in 0..3 {
            store.save(&Checkpoint::new("a", vec![state])).unwrap();
        }
        assert_eq!(store.prune("a", 1).unwrap(), 2);
        assert_eq!(store.load("a").unwrap().unwrap().state, vec![2]);
        assert!(store.remove("a").unwrap());
        assert!(store.load("a").unwrap().is_none());
        assert!(!store.remove("a").unwrap());
        cleanup(&root);
    }

    #[test]
    fn file_store_rejects_bad_version_without_writing() {
        let root = temp_root();
        let store = FileCheckpointStore::new(root.path());
        let mut bad = Checkpoint::new("a", vec![]);
        bad.version = CHECKPOINT_VERSION + 1;
        assert!(matches!(
            store.save(&bad),
            Err(CheckpointError::UnsupportedVersion { .. })
        ));
        assert!(store.is_empty().unwrap());
        cleanup(&root);
    }
}

#[cfg(test)]
mod index_tests {
    use super::*;

    fn temp_root() -> trit_test_support::TempDir {
        trit_test_support::TempDir::new("checkpoint-index").unwrap()
    }

    #[test]
    fn index_lists_latest_generations_sorted() {
        let root = temp_root();
        let store = FileCheckpointStore::new(root.path());
        assert!(store.index().unwrap().is_empty());
        store.save(&Checkpoint::new("b", vec![1, 2, 3])).unwrap();
        store.save(&Checkpoint::new("a/任务", vec![4])).unwrap();
        store.save(&Checkpoint::new("a/任务", vec![5, 6])).unwrap();
        let index = store.index().unwrap();
        assert_eq!(index.version, CHECKPOINT_VERSION);
        assert_eq!(index.len(), 2);
        assert_eq!(
            index
                .entries
                .iter()
                .map(|entry| entry.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a/任务", "b"]
        );
        let entry = index.get("a/任务").unwrap();
        assert_eq!(entry.generation, 2);
        assert!(entry.state_bytes > 10, "{entry:?}");
        assert_eq!(store.task_ids().unwrap(), vec!["a/任务", "b"]);
        assert!(store.index_json().unwrap().contains("a/任务"));
        assert!(store.index().unwrap().get("missing").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn index_ignores_the_lock_directory_while_held() {
        // 复审 M04：持锁时 `.lock/` 曾被当成任务目录，`hex_decode(".lock")` 让 index 报错。
        let root = temp_root();
        let store = FileCheckpointStore::new(root.path());
        store.save(&Checkpoint::new("t1", vec![9])).unwrap();
        let lock = store.lock().unwrap();
        let index = store.index().unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(index.get("t1").unwrap().generation, 1);
        assert_eq!(store.len().unwrap(), 1);
        assert_eq!(store.task_ids().unwrap(), vec!["t1"]);
        drop(lock);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_task_id_is_rejected_by_every_entry() {
        // 空 id 的十六进制是空串 ⇒ `task_dir("")` 就是版本目录，`remove("")` 会删掉全部任务。
        let root = temp_root();
        let store = FileCheckpointStore::new(root.path());
        store.save(&Checkpoint::new("keep", vec![1])).unwrap();
        assert!(matches!(
            store.save(&Checkpoint::new("", vec![2])),
            Err(CheckpointError::InvalidState(_))
        ));
        assert!(matches!(
            store.load(""),
            Err(CheckpointError::InvalidState(_))
        ));
        assert!(matches!(
            store.remove(""),
            Err(CheckpointError::InvalidState(_))
        ));
        assert!(matches!(
            store.prune("", 1),
            Err(CheckpointError::InvalidState(_))
        ));
        assert_eq!(store.task_ids().unwrap(), vec!["keep"], "既有任务必须还在");
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod lock_tests {
    use super::super::lock::{
        LockOwner, dir_is_unclaimed_and_parent_ok, local_owner, lock_dir, owner_write_is_contended,
        treats_as_occupied, try_lock_dir, write_owner,
    };
    use super::*;

    fn temp_root() -> trit_test_support::TempDir {
        trit_test_support::TempDir::new("checkpoint-lock").unwrap()
    }

    #[test]
    fn cross_process_lock_excludes_and_releases() {
        let root = temp_root();
        let first = FileCheckpointStore::new(root.path());
        let second = FileCheckpointStore::new(root.path());
        let lock = first.try_lock().unwrap().unwrap();
        assert_eq!(lock.path(), first.lock_path());
        assert!(second.try_lock().unwrap().is_none());
        assert!(matches!(
            first.lock_timeout(Duration::from_millis(20)),
            Err(CheckpointError::LockBusy)
        ));
        drop(lock);
        drop(second.try_lock().unwrap().expect("释放后可获取"));
        let _ = fs::remove_dir_all(&root);
    }

    /// 一个确定已经退出的进程 pid。
    ///
    /// 只有 unix / windows 有可靠的"起一个立刻退出的进程"的办法；第三平台上
    /// [`super::super::lock::process_alive`] 本来就返回 `None`（探测不可用），这个
    /// 夹具没有意义，整段连同用它的那条测试一起不编。
    #[cfg(any(unix, windows))]
    fn dead_pid() -> u32 {
        #[cfg(windows)]
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .expect("应能启动 cmd");
        #[cfg(unix)]
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("应能启动 true");
        let pid = child.id();
        child.wait().expect("等待子进程退出");
        pid
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn stale_lock_from_a_dead_process_is_recovered() {
        // 复审 M05：崩溃/kill 之后 `.lock/` 永久残留，后续进程只能一直超时。
        let root = temp_root();
        let store = FileCheckpointStore::new(root.path());
        let path = store.lock_path();
        fs::create_dir_all(&path).unwrap();
        let owner = LockOwner {
            pid: dead_pid(),
            host: local_owner().host,
            acquired_unix_ms: 0,
        };
        write_owner(&path, &owner).unwrap();
        assert!(store.try_lock().unwrap().is_none(), "残留目录仍占位");
        assert!(store.break_stale_lock().unwrap(), "死进程的锁应判为陈旧");
        let lock = store.try_lock().unwrap().expect("清理后应拿得到锁");
        assert_eq!(lock.owner_pid(), std::process::id());
        drop(lock);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fresh_ownerless_lock_is_not_stolen() {
        // `create_dir` 成功、`owner.json` 未落盘的窗口里，绝不能把新锁当残骸删掉。
        let root = temp_root();
        let store = FileCheckpointStore::new(root.path());
        fs::create_dir_all(store.lock_path()).unwrap();
        assert!(!store.break_stale_lock().unwrap(), "刚建的无主锁不能回收");
        assert!(store.try_lock().unwrap().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn drop_does_not_delete_a_taken_over_lock() {
        // 锁目录被别人重建后，旧持有者的 Drop 不能把新锁删掉。
        let root = temp_root();
        let store = FileCheckpointStore::new(root.path());
        let lock = store.try_lock().unwrap().unwrap();
        let other = LockOwner {
            pid: lock.owner_pid().wrapping_add(1),
            host: local_owner().host,
            acquired_unix_ms: 1,
        };
        fs::remove_file(store.lock_path().join(super::super::lock::OWNER_FILE)).unwrap();
        write_owner(&store.lock_path(), &other).unwrap();
        drop(lock);
        assert!(store.lock_path().is_dir(), "别人的锁不能被 Drop 删掉");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lock_dir_reports_busy_only_after_waiting_out_the_timeout() {
        let root = temp_root();
        let path = root.path().join("busy.lock");
        fs::create_dir_all(&path).unwrap();
        // 本进程活着 ⇒ 永远不会被判成陈旧，只能靠超时结束。
        write_owner(&path, &local_owner()).unwrap();
        let timeout = Duration::from_millis(120);
        let started = std::time::Instant::now();
        let error = lock_dir(&path, timeout).unwrap_err();
        assert!(
            matches!(error, CheckpointError::LockBusy),
            "被占时必须报 LockBusy，得到 {error:?}"
        );
        assert!(
            started.elapsed() >= timeout,
            "被占时要等满超时才返回，实际 {:?}",
            started.elapsed()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lock_dir_keeps_retrying_and_surfaces_the_real_error_on_timeout() {
        // 修前 `try_lock_dir(path)?` 让永久故障立刻上抛，5 秒重试语义形同虚设；
        // 这里钉住"必须先等满超时"和"超时后报的是真错、不是 LockBusy"两头。
        let root = temp_root();
        let blocker = root.path().join("blocker");
        fs::write(&blocker, b"not a directory").unwrap();
        let path = blocker.join("state.lock");
        let timeout = Duration::from_millis(120);
        let started = std::time::Instant::now();
        let error = lock_dir(&path, timeout).unwrap_err();
        assert!(
            matches!(error, CheckpointError::Io(_)),
            "永久故障要原样上抛，不能伪装成 LockBusy，得到 {error:?}"
        );
        assert!(
            started.elapsed() >= timeout,
            "故障要重试满超时才暴露，实际 {:?}",
            started.elapsed()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lock_dir_acquires_once_the_holder_releases_mid_wait() {
        let root = temp_root();
        let path = root.path().join("handoff.lock");
        let holder = try_lock_dir(&path).unwrap().expect("首次应拿得到锁");
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            drop(holder);
        });
        let lock = lock_dir(&path, Duration::from_secs(5)).expect("持有者释放后应拿到锁");
        assert_eq!(lock.owner_pid(), std::process::id());
        drop(lock);
        releaser.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn permission_denied_counts_as_occupied_unless_the_parent_is_broken() {
        let root = temp_root();
        let existing = root.path().join("taken.lock");
        fs::create_dir_all(&existing).unwrap();
        let missing = root.path().join("missing.lock");
        let blocker = root.path().join("blocker");
        fs::write(&blocker, b"not a directory").unwrap();
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let exists = std::io::Error::from(std::io::ErrorKind::AlreadyExists);
        let unrelated = std::io::Error::from(std::io::ErrorKind::InvalidInput);

        assert!(
            treats_as_occupied(&denied, &existing),
            "Windows 上被占的锁目录报 ACCESS_DENIED，路径存在就要按被占重试"
        );
        assert!(
            treats_as_occupied(&denied, &missing),
            "回收窗口里 path 已读不到（delete-pending）却仍报 ACCESS_DENIED：父目录建得动新目录就按被占重试"
        );
        assert!(
            !treats_as_occupied(&denied, &blocker.join("state.lock")),
            "父目录根本建不了新目录 ⇒ 是真故障，不能伪装成被占"
        );
        assert!(
            treats_as_occupied(&exists, &missing),
            "AlreadyExists 一律按被占处理"
        );
        assert!(
            !treats_as_occupied(&unrelated, &existing),
            "其余类别不是竞争，按故障上抛"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn owner_write_failures_split_into_contention_and_faults() {
        let already_exists = std::io::Error::from(std::io::ErrorKind::AlreadyExists);
        let not_found = std::io::Error::from(std::io::ErrorKind::NotFound);
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);

        assert!(
            owner_write_is_contended(&already_exists),
            "目录被回收后立刻被别人重建：写下去会覆盖新持有者的记录，必须退让"
        );
        assert!(owner_write_is_contended(&not_found), "目录已被回收");
        assert!(
            !owner_write_is_contended(&denied),
            "ACCESS_DENIED 光看错误类别判不出来，得再看目录状态（见下一条）"
        );
    }

    #[test]
    fn unclaimed_lock_dirs_are_contention_unless_the_parent_is_broken() {
        let root = temp_root();
        let gone = root.path().join("gone.lock");
        let fresh = root.path().join("fresh.lock");
        fs::create_dir_all(&fresh).unwrap();
        let claimed = root.path().join("claimed.lock");
        fs::create_dir_all(&claimed).unwrap();
        write_owner(&claimed, &local_owner()).unwrap();
        let blocker = root.path().join("blocker");
        fs::write(&blocker, b"not a directory").unwrap();

        assert!(
            dir_is_unclaimed_and_parent_ok(&gone),
            "目录已被回收让出 ⇒ 竞争"
        );
        assert!(
            dir_is_unclaimed_and_parent_ok(&fresh),
            "目录还在但没人认领、父目录健康 ⇒ 是并发回收占着句柄，不是环境坏了"
        );
        assert!(
            !dir_is_unclaimed_and_parent_ok(&claimed),
            "目录里已有别人的 owner.json ⇒ 不能当无主处理"
        );
        assert!(
            !dir_is_unclaimed_and_parent_ok(&blocker.join("state.lock")),
            "父目录建不动新目录 ⇒ 真故障，必须上抛"
        );
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod restore_tests {
    use super::*;
    use crate::{CancelToken, RuntimeConfig, run_resumable};

    struct Counter {
        done: usize,
        target: usize,
    }

    impl ResumableTask for Counter {
        fn step(&mut self, _ctx: &StepContext) -> Progress {
            self.done += 1;
            if self.done >= self.target {
                Progress::Done
            } else {
                Progress::Yield
            }
        }
    }

    impl CheckpointTask for Counter {
        fn save_state(&self) -> Result<Vec<u8>, CheckpointError> {
            Ok(self.done.to_le_bytes().to_vec())
        }
    }

    struct Restorer;

    impl TaskRestorer for Restorer {
        fn restore(
            &self,
            task_id: &str,
            state: &[u8],
        ) -> Result<Box<dyn CheckpointTask>, CheckpointError> {
            if task_id != "counter" {
                return Err(CheckpointError::UnknownTask(task_id.to_string()));
            }
            let bytes: [u8; 8] = state
                .try_into()
                .map_err(|_| CheckpointError::InvalidState("bad length".to_string()))?;
            Ok(Box::new(Counter {
                done: usize::from_le_bytes(bytes),
                target: 10,
            }))
        }
    }

    struct Factory;

    impl TaskFactory for Factory {
        fn create(&self, task_id: &str) -> Result<Box<dyn CheckpointTask>, CheckpointError> {
            if task_id != "counter" {
                return Err(CheckpointError::UnknownTask(task_id.to_string()));
            }
            Ok(Box::new(Counter {
                done: 0,
                target: 10,
            }))
        }
    }

    fn defs() -> Vec<ResumableSpecDef> {
        vec![ResumableSpecDef::new("counter", vec![])]
    }

    fn run(specs: Vec<ResumableSpec>) -> crate::ResumableReport {
        run_resumable(specs, RuntimeConfig::new(1), CancelToken::new()).unwrap()
    }

    #[test]
    fn memory_source_resumes_mid_task() {
        let mut source = CheckpointStore::new();
        source
            .insert(
                save_checkpoint(
                    "counter",
                    &Counter {
                        done: 3,
                        target: 10,
                    },
                )
                .unwrap(),
            )
            .unwrap();
        let specs = restore_specs(defs(), &source, &Restorer, &Factory).unwrap();
        let report = run(specs);
        assert_eq!(report.completed, vec!["counter"]);
        assert_eq!(report.steps, 7, "从第 3 步恢复后只应再走 7 步");
    }

    #[test]
    fn file_source_resumes_mid_task() {
        let root = trit_test_support::TempDir::new("restore").unwrap();
        let store = FileCheckpointStore::new(root.path());
        store
            .save(
                &save_checkpoint(
                    "counter",
                    &Counter {
                        done: 3,
                        target: 10,
                    },
                )
                .unwrap(),
            )
            .unwrap();
        let specs = restore_specs(defs(), &store, &Restorer, &Factory).unwrap();
        let report = run(specs);
        assert_eq!(report.completed, vec!["counter"]);
        assert_eq!(report.steps, 7);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_checkpoint_uses_factory() {
        let source = CheckpointStore::new();
        let specs = restore_specs(defs(), &source, &Restorer, &Factory).unwrap();
        let report = run(specs);
        assert_eq!(report.completed, vec!["counter"]);
        assert_eq!(report.steps, 10);
    }
}
