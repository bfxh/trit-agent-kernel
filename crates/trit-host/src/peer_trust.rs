//! 局域网对端信任库。
//!
//! 信任库落在**用户目录**，绝不落在 workspace：workspace 在信任模型里是可写的，
//! 信任根放进可写目录等于没有信任根。
//!
//! 两种信任路径，都由本机开关 `open_switch` 决定走哪条：
//!
//! - `open_switch == false`（默认）：陌生对端必须由本机的人显式接受一次，接受后
//!   写进信任库并**永久有效**，重启、换会话都不需要再配对。
//! - `open_switch == true`：陌生对端只要发了通知就放行，不再等同意。这等于把
//!   「接受」这一步外包给了开关，所以默认必须是关的。
//!
//! 无论走哪条，传输数据与操控本机都会通知本机账号——通知是审计线，不是同意书。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::peer_identity::{HostFacts, PeerIdentity};

pub const TRUST_SCHEMA: &str = "trit.peer-trust/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairingState {
    Trusted,
    Revoked,
}

/// 一条已配对记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerRecord {
    pub fingerprint: String,
    pub public_key: String,
    pub facts: HostFacts,
    pub state: PairingState,
    pub paired_at_unix: u64,
    pub last_seen_unix: u64,
}

/// 一次连接请求的准入结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    /// 已配对：直接放行（仍然会通知）。
    Trusted,
    /// 开关已开且对端陌生：通知后放行，不等同意。
    NotifyOnly,
    /// 陌生对端且开关关闭：必须本机人工接受。
    NeedsApproval,
    /// 明确拒绝。
    Denied(String),
}

impl Admission {
    pub fn is_admitted(&self) -> bool {
        matches!(self, Self::Trusted | Self::NotifyOnly)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustStore {
    pub schema: String,
    /// 本机是否开启「通知后免同意」。默认必须为 false。
    pub open_switch: bool,
    /// 按指纹排序，保证落盘字节稳定、便于比对。
    pub peers: BTreeMap<String, PeerRecord>,
}

impl Default for TrustStore {
    fn default() -> Self {
        Self {
            schema: TRUST_SCHEMA.to_owned(),
            open_switch: false,
            peers: BTreeMap::new(),
        }
    }
}

impl TrustStore {
    /// 从磁盘读；文件不存在返回默认空库（首次运行），其余错误一律失败。
    pub fn load(path: &Path) -> Result<Self, String> {
        // 读也要拒符号链接：否则本机会去读一份它自己没打算用的信任库。
        if let Ok(meta) = std::fs::symlink_metadata(path)
            && crate::tools::is_reparse_point(&meta)
        {
            return Err(format!(
                "信任库路径是符号链接，拒绝读取：{}",
                path.display()
            ));
        }
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(format!("读信任库 {} 失败：{error}", path.display())),
        };
        let store: Self = serde_json::from_str(&text)
            .map_err(|error| format!("解析信任库 {} 失败：{error}", path.display()))?;
        if store.schema != TRUST_SCHEMA {
            return Err(format!(
                "信任库 schema 不认识：{}（期望 {TRUST_SCHEMA}）",
                store.schema
            ));
        }
        Ok(store)
    }

    /// 原子落盘：先写临时文件再改名，避免断电留下半截信任库。
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Ok(meta) = std::fs::symlink_metadata(path)
            && crate::tools::is_reparse_point(&meta)
        {
            return Err(format!(
                "信任库路径是符号链接，拒绝写入：{}",
                path.display()
            ));
        }
        let parent = path
            .parent()
            .ok_or_else(|| format!("信任库路径没有父目录：{}", path.display()))?;
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("建目录 {} 失败：{error}", parent.display()))?;
        let tmp = path.with_extension("json.tmp");
        if let Ok(meta) = std::fs::symlink_metadata(&tmp)
            && crate::tools::is_reparse_point(&meta)
        {
            return Err(format!("临时文件是符号链接，拒绝写入：{}", tmp.display()));
        }
        let mut bytes = serde_json::to_vec_pretty(self)
            .map_err(|error| format!("序列化信任库失败：{error}"))?;
        bytes.push(b'\n');
        std::fs::write(&tmp, &bytes)
            .map_err(|error| format!("写 {} 失败：{error}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|error| {
            let _ = std::fs::remove_file(&tmp);
            format!("改名到 {} 失败：{error}", path.display())
        })
    }

    /// 判定一次连接请求。
    pub fn admit(&self, identity: &PeerIdentity) -> Admission {
        match self.peers.get(&identity.fingerprint) {
            Some(record) if record.state == PairingState::Trusted => Admission::Trusted,
            // 撤销是显式动作：开关开着也不能把已撤销的对端放回来。
            Some(_) => Admission::Denied("该对端已被撤销信任".to_owned()),
            None if self.open_switch => Admission::NotifyOnly,
            None => Admission::NeedsApproval,
        }
    }

    /// 人工接受后写入永久信任。
    pub fn pair(&mut self, identity: &PeerIdentity, now_unix: u64) {
        let previous = self.peers.get(&identity.fingerprint);
        let paired_at = previous.map_or(now_unix, |record| record.paired_at_unix);
        self.peers.insert(
            identity.fingerprint.clone(),
            PeerRecord {
                fingerprint: identity.fingerprint.clone(),
                public_key: identity.public_key.clone(),
                facts: identity.facts.clone(),
                state: PairingState::Trusted,
                paired_at_unix: paired_at,
                last_seen_unix: now_unix,
            },
        );
    }

    /// 撤销信任；返回是否确实有一条记录被改。
    pub fn revoke(&mut self, fingerprint: &str) -> bool {
        match self.peers.get_mut(fingerprint) {
            Some(record) if record.state == PairingState::Trusted => {
                record.state = PairingState::Revoked;
                true
            }
            _ => false,
        }
    }

    pub fn trusted_peers(&self) -> impl Iterator<Item = &PeerRecord> {
        self.peers
            .values()
            .filter(|record| record.state == PairingState::Trusted)
    }
}

/// 信任库默认路径：用户目录下的 `trit/peer-trust.json`。
pub fn default_trust_path() -> Result<PathBuf, String> {
    let base = user_state_dir()?;
    Ok(base.join("trit").join("peer-trust.json"))
}

fn user_state_dir() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.trim().is_empty()
        {
            return Ok(PathBuf::from(local));
        }
    }
    if let Ok(state) = std::env::var("XDG_STATE_HOME")
        && !state.trim().is_empty()
    {
        return Ok(PathBuf::from(state));
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map_err(|_| "找不到用户目录：HOME / USERPROFILE 都未设置".to_owned())?;
    if home.trim().is_empty() {
        return Err("用户目录为空".to_owned());
    }
    Ok(PathBuf::from(home).join(".local").join("state"))
}

/// 把路径解析成「已存在的最深祖先的规范化路径 + 剩余字面分量」。
///
/// 路径可能还不存在（首次运行时连信任库目录都没建），`canonicalize` 会直接失败，
/// 所以只规范化最深的存在祖先。剩下不存在的分量按字面拼回去——不能规范化就意味着
/// 无法证明它指向哪里，因此含 `..` 或解析不出祖先的路径一律拒绝（fail-closed）。
pub fn resolve_lexically(path: &Path) -> Result<PathBuf, String> {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut head = path.to_path_buf();
    loop {
        if let Ok(real) = std::fs::canonicalize(&head) {
            let mut out = real;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return Ok(out);
        }
        let Some(name) = head.file_name().map(|name| name.to_os_string()) else {
            return Err(format!("路径无法解析：{}", path.display()));
        };
        tail.push(name);
        if !head.pop() {
            return Err(format!("路径无法解析：{}", path.display()));
        }
    }
}

/// 信任根（信任库、本机私钥）必须落在用户状态目录里。
///
/// 落在别处——尤其是 workspace 里——等于把信任根交给可写的一方：
/// 任何能写那个目录的人都能预先配对任意对端，撤销与免同意开关都拦不住。
pub fn ensure_inside_state_dir(path: &Path, what: &str) -> Result<(), String> {
    let state = user_state_dir()?;
    // 状态目录本身也可能还没建（全新机器上的 `~/.local/state`）：用同一套词法解析，
    // 否则首次配对会因为「信任根目录还不存在」而被自己拦死。已存在的祖先照样规范化，
    // 符号链接逃逸仍然拦得住。
    let state_real = resolve_lexically(&state)?;
    let real = resolve_lexically(path)?;
    if !real.starts_with(&state_real) {
        return Err(format!(
            "{what} 必须落在用户状态目录 {} 之内，拒绝 {}",
            state_real.display(),
            path.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer_identity::LocalIdentity;

    fn identity() -> PeerIdentity {
        LocalIdentity::generate().unwrap().0.identity()
    }

    fn temp_path(tag: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "trit-peer-trust-{tag}-{}-{:?}.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn unknown_peer_needs_approval_by_default() {
        let store = TrustStore::default();
        assert!(!store.open_switch, "免同意开关默认必须关闭");
        assert_eq!(store.admit(&identity()), Admission::NeedsApproval);
    }

    #[test]
    fn paired_peer_is_trusted_forever_and_survives_reload() {
        let path = temp_path("forever");
        let peer = identity();
        let mut store = TrustStore::default();
        store.pair(&peer, 100);
        assert_eq!(store.admit(&peer), Admission::Trusted);

        store.save(&path).unwrap();
        let reloaded = TrustStore::load(&path).unwrap();
        assert_eq!(reloaded.admit(&peer), Admission::Trusted);
        assert_eq!(reloaded.peers[&peer.fingerprint].paired_at_unix, 100);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn open_switch_admits_strangers_without_consent() {
        let store = TrustStore {
            open_switch: true,
            ..Default::default()
        };
        assert_eq!(store.admit(&identity()), Admission::NotifyOnly);
    }

    #[test]
    fn revocation_beats_the_open_switch() {
        let peer = identity();
        let mut store = TrustStore::default();
        store.pair(&peer, 1);
        assert!(store.revoke(&peer.fingerprint));
        store.open_switch = true;
        assert!(
            matches!(store.admit(&peer), Admission::Denied(_)),
            "开关不能把已撤销的对端放回来"
        );
        assert!(!store.revoke(&peer.fingerprint), "重复撤销应返回 false");
    }

    #[test]
    fn save_refuses_to_follow_a_symlink() {
        let path = temp_path("symlink");
        let decoy = temp_path("decoy");
        std::fs::write(&decoy, "{}").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&decoy, &path).unwrap();
            let error = TrustStore::default().save(&path).unwrap_err();
            assert!(error.contains("符号链接"), "{error}");
            assert_eq!(std::fs::read_to_string(&decoy).unwrap(), "{}");
            let error = TrustStore::load(&path).unwrap_err();
            assert!(error.contains("拒绝读取"), "{error}");
        }
        #[cfg(not(unix))]
        {
            // Windows 上不造符号链接（需要特权），只确认普通写入可用。
            TrustStore::default().save(&path).unwrap();
            assert!(path.is_file());
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&decoy);
    }

    #[test]
    fn unknown_schema_is_rejected_instead_of_guessed() {
        let path = temp_path("schema");
        std::fs::write(&path, r#"{"schema":"别的","open_switch":false,"peers":{}}"#).unwrap();
        let error = TrustStore::load(&path).unwrap_err();
        assert!(error.contains("schema"), "{error}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_file_yields_an_empty_store_not_an_error() {
        let path = temp_path("missing");
        let store = TrustStore::load(&path).unwrap();
        assert!(store.peers.is_empty());
        assert!(!store.open_switch);
    }

    #[test]
    fn lexical_resolution_handles_paths_that_do_not_exist_yet() {
        let base = std::env::temp_dir();
        let real = std::fs::canonicalize(&base).unwrap();
        let resolved =
            resolve_lexically(&base.join("trit-not-created-yet").join("trust.json")).unwrap();
        assert_eq!(
            resolved,
            real.join("trit-not-created-yet").join("trust.json")
        );
    }

    #[test]
    fn trust_root_cannot_escape_the_state_dir_through_parent_components() {
        // 默认路径是 <状态目录>/trit/peer-trust.json，往上三跳才真的离开状态目录。
        let escaped = default_trust_path()
            .unwrap()
            .join("..")
            .join("..")
            .join("..")
            .join("escaped-trust.json");
        let error = ensure_inside_state_dir(&escaped, "信任库").unwrap_err();
        // 两个平台都拒绝，但理由不同：Windows 上 `..` 被系统按字面折叠后能解析出来，
        // 于是报「必须落在用户状态目录之内」；unix 上 `..` 之前的不存在分量让
        // canonicalize 失败，按 fail-closed 报「路径无法解析」。两种都是拒绝。
        assert!(
            error.contains("用户状态目录") || error.contains("路径无法解析"),
            "{error}"
        );
    }

    #[test]
    fn trust_root_outside_the_state_dir_is_refused() {
        let inside = default_trust_path().unwrap();
        assert!(ensure_inside_state_dir(&inside, "信任库").is_ok());
        assert!(ensure_inside_state_dir(&inside.with_file_name("peer-key.pkcs8"), "密钥").is_ok());

        // 临时目录在 Windows 上就在 LOCALAPPDATA 里，不能当「外面」用。
        let outside = std::env::current_dir().unwrap().join("trust.json");
        let error = ensure_inside_state_dir(&outside, "信任库").unwrap_err();
        assert!(error.contains("用户状态目录"), "{error}");
    }

    #[test]
    fn trust_root_is_accepted_before_the_state_dir_exists() {
        // 全新 Linux 机器上 `~/.local/state` 还没建：这时默认路径必须判「通过」，
        // 否则首次配对在干净机器上直接把自己拦死。构造一个状态目录下的深路径，
        // 不依赖本机是否已有该目录。
        let probe = user_state_dir()
            .unwrap()
            .join("trit")
            .join("not-created-yet")
            .join("peer-trust.json");
        assert!(ensure_inside_state_dir(&probe, "信任库").is_ok());
    }
}
