//! 本机身份与对端身份。
//!
//! 信任锚是 Ed25519 公钥，**不是**主机名或硬件信息：主机名可以随便改，CPU 型号、
//! 内存容量、操作系统版本都能伪造或撞车。主机名与系统/硬件信息只承担一个职责——
//! 让本机的人在通知里认出「这是不是我那台机器」，从而决定要不要接受。
//!
//! 指纹 = 公钥的 SHA-256，形如 `SHA256:<64 位十六进制>`。配对时人工核对的就是它。

use ring::digest::{Context, SHA256};
use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};

/// 对端自报的系统/硬件信息。
///
/// 全部字段都是**对端自报**的，不可用于鉴权，只用于人工辨认。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostFacts {
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub cpu: String,
    /// 物理内存总量；采集不到时为 `None`，不要编造。
    pub memory_total_bytes: Option<u64>,
}

impl HostFacts {
    /// 采集本机事实。采集不到的项目写 `unknown` / `None`，不猜。
    pub fn collect() -> Self {
        Self {
            hostname: hostname(),
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            cpu: cpu_model(),
            memory_total_bytes: total_memory_bytes(),
        }
    }

    /// 给人看的一行摘要，进通知正文。
    pub fn summary(&self) -> String {
        let memory = match self.memory_total_bytes {
            Some(bytes) => format!("{} GiB", bytes / (1024 * 1024 * 1024)),
            None => "未知".to_owned(),
        };
        format!(
            "{} · {} · {} · {} · 内存 {}",
            self.hostname, self.os, self.arch, self.cpu, memory
        )
    }
}

/// 一个对端的身份：公钥 + 指纹 + 自报事实。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerIdentity {
    pub facts: HostFacts,
    /// Ed25519 公钥的十六进制（32 字节 → 64 个字符）。
    pub public_key: String,
    /// `SHA256:<hex>`，必须等于 `public_key` 的 SHA-256，否则视为畸形身份。
    pub fingerprint: String,
}

impl PeerIdentity {
    /// 校验自报身份自洽：指纹必须真的是这把公钥的摘要。
    ///
    /// 不自洽的身份直接拒掉——否则对端可以拿一把公钥配一个别人的指纹，
    /// 在通知里显示成已配对的机器。
    pub fn is_well_formed(&self) -> bool {
        let Ok(bytes) = unhex(&self.public_key) else {
            return false;
        };
        if bytes.len() != 32 {
            return false;
        }
        fingerprint_of(&bytes) == self.fingerprint
    }
}

/// 公钥的 SHA-256 指纹。
pub fn fingerprint_of(public_key: &[u8]) -> String {
    let mut context = Context::new(&SHA256);
    context.update(public_key);
    format!("SHA256:{}", hex(context.finish().as_ref()))
}

/// 小写十六进制编码。
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// 本机身份：持有私钥，能对挑战签名。
pub struct LocalIdentity {
    keypair: Ed25519KeyPair,
    public_key: Vec<u8>,
    fingerprint: String,
}

impl LocalIdentity {
    /// 生成新身份，返回 `(身份, PKCS#8 私钥字节)`。
    ///
    /// 私钥字节由调用方落盘；本模块不碰文件系统，避免把密钥写进 workspace。
    pub fn generate() -> Result<(Self, Vec<u8>), String> {
        let document = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|error| format!("生成 Ed25519 密钥失败：{error}"))?;
        let pkcs8 = document.as_ref().to_vec();
        let identity = Self::from_pkcs8(&pkcs8)?;
        Ok((identity, pkcs8))
    }

    pub fn from_pkcs8(pkcs8: &[u8]) -> Result<Self, String> {
        let keypair = Ed25519KeyPair::from_pkcs8(pkcs8)
            .map_err(|error| format!("读取 Ed25519 私钥失败：{error}"))?;
        let public_key = keypair.public_key().as_ref().to_vec();
        let fingerprint = fingerprint_of(&public_key);
        Ok(Self {
            keypair,
            public_key,
            fingerprint,
        })
    }

    pub fn public_key(&self) -> &[u8] {
        &self.public_key
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// 对消息签名。
    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.keypair.sign(message).as_ref().to_vec()
    }

    /// 本机对外声明的身份。
    pub fn identity(&self) -> PeerIdentity {
        PeerIdentity {
            facts: HostFacts::collect(),
            public_key: hex(&self.public_key),
            fingerprint: self.fingerprint.clone(),
        }
    }
}

/// 读或建本机密钥。
///
/// 密钥落用户目录、绝不进 workspace；路径是符号链接就拒绝——否则攻击者可以用一个
/// 链接把私钥写到别处，或者让本机去读一份它自己没打算用的密钥。
pub fn load_or_create_key(key_path: &std::path::Path) -> Result<LocalIdentity, String> {
    if let Ok(meta) = std::fs::symlink_metadata(key_path)
        && crate::tools::is_reparse_point(&meta)
    {
        return Err(format!(
            "密钥路径是符号链接，拒绝使用：{}",
            key_path.display()
        ));
    }
    match std::fs::read(key_path) {
        Ok(bytes) => LocalIdentity::from_pkcs8(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let (identity, pkcs8) = LocalIdentity::generate()?;
            let parent = key_path
                .parent()
                .ok_or_else(|| format!("密钥路径没有父目录：{}", key_path.display()))?;
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("建目录 {} 失败：{error}", parent.display()))?;
            let tmp = key_path.with_extension("pkcs8.tmp");
            write_private(&tmp, &pkcs8)?;
            std::fs::rename(&tmp, key_path).map_err(|error| {
                let _ = std::fs::remove_file(&tmp);
                format!("改名到 {} 失败：{error}", key_path.display())
            })?;
            Ok(identity)
        }
        Err(error) => Err(format!("读密钥 {} 失败：{error}", key_path.display())),
    }
}

#[cfg(unix)]
fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| format!("写 {} 失败：{error}", path.display()))?;
    file.write_all(bytes)
        .map_err(|error| format!("写 {} 失败：{error}", path.display()))
}

#[cfg(not(unix))]
fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    // Windows 上靠用户目录 ACL 保护；不额外降权限，避免把文件设成别人读不了。
    std::fs::write(path, bytes).map_err(|error| format!("写 {} 失败：{error}", path.display()))
}

/// 用对端公钥验签。验不过就是验不过，不做任何降级。
pub fn verify(public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    UnparsedPublicKey::new(&ED25519, public_key)
        .verify(message, signature)
        .is_ok()
}

/// 十六进制解码；奇数长度或非十六进制字符都算错。
pub fn unhex(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) {
        return Err("十六进制长度必须为偶数".to_owned());
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = digit(pair[0])?;
        let lo = digit(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn digit(byte: u8) -> Result<u8, String> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(format!("非法十六进制字符 0x{byte:02x}")),
    }
}

fn hostname() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    "unknown".to_owned()
}

fn cpu_model() -> String {
    #[cfg(target_os = "windows")]
    {
        if let Ok(value) = std::env::var("PROCESSOR_IDENTIFIER") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = std::fs::read_to_string("/proc/cpuinfo") {
            for line in text.lines() {
                if let Some((_, value)) = line.split_once(':') {
                    if line.starts_with("model name") {
                        let trimmed = value.trim();
                        if !trimmed.is_empty() {
                            return trimmed.to_owned();
                        }
                    }
                }
            }
        }
    }
    "unknown".to_owned()
}

fn total_memory_bytes() -> Option<u64> {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        // 采集失败就返回 None：身份信息缺一项比编一项好。
        (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.ullTotalPhys)
    }
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in text.lines() {
            let Some(rest) = line.strip_prefix("MemTotal:") else {
                continue;
            };
            let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return kib.checked_mul(1024);
        }
        None
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_identity_round_trips_through_pkcs8() {
        let (identity, pkcs8) = LocalIdentity::generate().unwrap();
        let restored = LocalIdentity::from_pkcs8(&pkcs8).unwrap();
        assert_eq!(restored.fingerprint(), identity.fingerprint());
        assert_eq!(restored.public_key(), identity.public_key());
    }

    #[test]
    fn signature_verifies_only_for_the_same_key_and_message() {
        let (identity, _) = LocalIdentity::generate().unwrap();
        let (other, _) = LocalIdentity::generate().unwrap();
        let signature = identity.sign(b"challenge");

        assert!(verify(identity.public_key(), b"challenge", &signature));
        assert!(!verify(identity.public_key(), b"challenge!", &signature));
        assert!(!verify(other.public_key(), b"challenge", &signature));
    }

    #[test]
    fn fingerprint_is_bound_to_the_public_key() {
        let (identity, _) = LocalIdentity::generate().unwrap();
        let declared = identity.identity();
        assert!(declared.is_well_formed());

        // 换一把公钥但留着原指纹：必须判畸形，否则对端能冒充已配对机器。
        let mut forged = declared.clone();
        forged.public_key = hex(&other_public_key());
        assert!(!forged.is_well_formed());
    }

    fn other_public_key() -> Vec<u8> {
        LocalIdentity::generate().unwrap().0.public_key().to_vec()
    }

    #[test]
    fn malformed_hex_is_rejected() {
        assert!(unhex("abc").is_err());
        assert!(unhex("zz").is_err());
        assert_eq!(unhex("0aFf").unwrap(), [0x0a, 0xff]);
    }

    #[test]
    fn collected_facts_never_claim_more_than_they_know() {
        let facts = HostFacts::collect();
        assert!(!facts.hostname.is_empty());
        assert!(!facts.os.is_empty());
        assert!(!facts.summary().is_empty());
    }
}
