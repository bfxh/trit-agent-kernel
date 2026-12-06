//! 局域网对端链路：握手、准入、收件箱数据传输、远程操控。
//!
//! 握手是双向挑战-应答：双方各出一个 32 字节随机 nonce，签名覆盖
//! 「协议版本 + 双方指纹 + 双方 nonce」同一份文本，因此
//!
//! - 对端必须持有与所报指纹对应的私钥（冒充不了已配对机器）；
//! - 签名绑定了两个 nonce，重放旧连接的签名过不了；
//! - 服务端也签名，客户端能确认自己连的是本机，而不是局域网里的冒充者。
//!
//! 准入由 [`crate::peer_trust::TrustStore`] 决定；**每一条**准入与每一次数据传输
//! 都会通知本机账号。通知发不出去时，「通知后免同意」这条路径直接拒绝——
//! 静默放行等于把审计线拆了。
//!
//! # 远程操控
//!
//! 操控比传数据危险一个量级，所以它不跟着信任走：
//!
//! - 信任只决定**连接**能不能进来；每一条操控请求都要本机单独批准，
//!   配对过、免同意开关开着都不例外；
//! - 批准通知必须把完整命令行显示出来，通知正文放不下就拒绝执行——
//!   人批准的东西必须能被完整看到；
//! - 通知发不出去就不执行（fail closed）；
//! - 执行一律在 [`crate::appcontainer`] 里，工作目录是配置里指定的操控目录，
//!   写不出这个目录；标准输入接到 `NUL`，命令不可能挂住等本机输入。
//!
//! 免同意开关（`open_switch`）只作用于连接准入，不作用于操控。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::agreement::{EphemeralPrivateKey, UnparsedPublicKey, X25519, agree_ephemeral};
use ring::digest;
use ring::hkdf;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use crate::peer_identity::{LocalIdentity, PeerIdentity, unhex, verify};
use crate::peer_notify;
use crate::peer_trust::{Admission, TrustStore};

pub const LINK_PROTOCOL: &str = "trit.peer-link/v2";

/// 单次传输的字节上限。帧头本身受 `trit_orch::MAX_FRAME_BYTES` 约束。
pub const MAX_TRANSFER_BYTES: u64 = 64 * 1024 * 1024;

/// 一条操控请求最多带多少个参数。
pub const MAX_CONTROL_ARGS: usize = 64;

const NONCE_BYTES: usize = 32;

/// 客户端 → 服务端。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ClientMessage {
    Hello {
        protocol: String,
        identity: PeerIdentity,
        nonce: String,
        /// 临时 X25519 公钥（十六进制）。它进签名文本，所以中间人改不动。
        ephemeral: String,
    },
    Auth {
        signature: String,
    },
    /// 推送文件：先发本帧，再发 `len` 字节原始内容。
    Push {
        path: String,
        len: u64,
    },
    /// 从收件箱取文件。只允许收件箱内的相对路径。
    Pull {
        path: String,
    },
    /// 请求在本机沙箱里执行一条命令。服务端回 [`ServerMessage::ExecResult`]。
    Exec {
        program: String,
        args: Vec<String>,
    },
    Bye,
}

/// 服务端 → 客户端。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ServerMessage {
    Challenge {
        identity: PeerIdentity,
        nonce: String,
        /// 临时 X25519 公钥（十六进制）。它进签名文本，所以中间人改不动。
        ephemeral: String,
    },
    AuthResult {
        admitted: bool,
        reason: String,
        signature: String,
    },
    /// 陌生对端正在等本机人工接受；`timeout_secs` 后自动拒绝。
    Pending {
        reason: String,
        timeout_secs: u64,
    },
    Ack {
        ok: bool,
        detail: String,
    },
    /// 拉取结果：先发本帧，再发 `len` 字节原始内容。
    Data {
        ok: bool,
        detail: String,
        len: u64,
    },
    /// 操控结果。`ok == false` 时 `code` 恒为 -1，且输出为空。
    ExecResult {
        ok: bool,
        detail: String,
        code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        truncated: bool,
    },
}

/// 一条待批准的操控请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlRequest {
    pub id: String,
    pub fingerprint: String,
    pub hostname: String,
    pub program: String,
    pub args: Vec<String>,
    pub state: ControlState,
    pub requested_at_unix: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlState {
    Pending,
    Approved,
    Denied,
}

#[derive(Debug, Clone)]
pub struct LinkConfig {
    pub trust_path: PathBuf,
    /// 收发文件的唯一根目录。默认在用户目录下，不在 workspace。
    pub inbox: PathBuf,
    /// 远程操控的工作目录：沙箱只能在这里读写。
    pub control_workspace: PathBuf,
    /// 是否允许对端请求操控。默认关闭，要本机显式打开。
    pub allow_control: bool,
    /// 单条操控请求等本机批准的时限；到点不执行。
    pub control_timeout: Duration,
    /// 陌生对端等待人工接受的时限；到点拒绝。
    pub approval_timeout: Duration,
    pub poll_interval: Duration,
    pub read_timeout: Duration,
    pub max_connections: usize,
    /// 写超时。缺了它，对端只要不读就能把 `write_all` 永久挂住，整条监听跟着死。
    pub write_timeout: Duration,
    /// 同时等待人工接受的陌生对端上限：超了直接拒绝，不让它们占满连接槽。
    pub max_pending: usize,
    /// 收件箱总字节上限。
    pub max_inbox_bytes: u64,
    /// 单条连接每分钟的操作上限（推送、取走、操控各算一次）。
    pub max_ops_per_minute: u32,
    /// 待批准连接计数；克隆共享同一份，跨线程生效。
    pending: Arc<AtomicUsize>,
    /// 覆盖系统通知：程序 + 固定参数，标题与正文走环境变量。
    /// `None` 用系统通知（Windows toast）。测试与非 Windows 平台用它接入通知程序。
    pub notify_command: Option<Vec<String>>,
}

impl LinkConfig {
    pub fn new(trust_path: PathBuf, inbox: PathBuf, control_workspace: PathBuf) -> Self {
        Self {
            trust_path,
            inbox,
            control_workspace,
            allow_control: false,
            control_timeout: Duration::from_secs(120),
            approval_timeout: Duration::from_secs(120),
            poll_interval: Duration::from_secs(1),
            read_timeout: Duration::from_secs(30),
            max_connections: 8,
            write_timeout: Duration::from_secs(30),
            max_pending: 2,
            max_inbox_bytes: 1024 * 1024 * 1024,
            max_ops_per_minute: 60,
            pending: Arc::new(AtomicUsize::new(0)),
            notify_command: None,
        }
    }
}

/// 发通知：优先用配置里的通知命令，否则走系统通知。失败一律返回 `Err`。
fn notify(config: &LinkConfig, title: &str, body: &str) -> Result<(), String> {
    match &config.notify_command {
        Some(command) => peer_notify::notify_with_command(command, title, body),
        None => peer_notify::notify(title, body),
    }
}

/// 握手失败或被拒的原因。全部是确定失败，不存在「不确定是否已执行」的状态——
/// 握手阶段还没有任何副作用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    Protocol(String),
    Rejected(String),
    Io(String),
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol(message) => write!(f, "链路协议：{message}"),
            Self::Rejected(message) => write!(f, "对端拒绝：{message}"),
            Self::Io(message) => write!(f, "链路 io：{message}"),
        }
    }
}

impl std::error::Error for LinkError {}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn random_nonce() -> Result<String, LinkError> {
    let mut bytes = [0u8; NONCE_BYTES];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| LinkError::Io("生成随机 nonce 失败".to_owned()))?;
    Ok(crate::peer_identity::hex(&bytes))
}

/// 双方签名的同一份文本。字段顺序固定，改动即破坏互操作。
///
/// 临时公钥必须在里面：会话密钥是从 ECDH 派生的，中间人只要能换掉临时公钥就能
/// 单独跟两端各算一把密钥、把整条会话变成明文镜像。签名绑住它，换了就验不过。
fn transcript(
    client: &str,
    client_nonce: &str,
    client_ephemeral: &str,
    server: &str,
    server_nonce: &str,
    server_ephemeral: &str,
) -> Vec<u8> {
    format!(
        "{LINK_PROTOCOL}\n{client}\n{client_nonce}\n{client_ephemeral}\n\
         {server}\n{server_nonce}\n{server_ephemeral}"
    )
    .into_bytes()
}

/// 把收件箱内的相对路径解析成绝对路径。
///
/// 只接受相对路径；`..`、盘符、冒号一律拒绝。符号链接逃逸在写入前再查一次
/// （见 [`write_inbox_file`]），因为收件箱里的东西可能已经被别的对端写过。
pub fn resolve_inbox_path(inbox: &Path, relative: &str) -> Result<PathBuf, LinkError> {
    let normalized = relative.replace('\\', "/");
    if normalized.trim().is_empty() {
        return Err(LinkError::Protocol("路径为空".to_owned()));
    }
    if normalized.starts_with('/') || normalized.contains(':') {
        return Err(LinkError::Protocol(format!(
            "只接受收件箱内的相对路径：{relative}"
        )));
    }
    let mut out = inbox.to_path_buf();
    for segment in normalized.split('/') {
        match segment {
            "" | "." => continue,
            ".." => return Err(LinkError::Protocol(format!("路径不能包含 ..：{relative}"))),
            other if is_reserved_device_name(other) => {
                return Err(LinkError::Protocol(format!(
                    "路径不能使用 Windows 保留设备名：{relative}"
                )));
            }
            other => out.push(other),
        }
    }
    if out == inbox {
        return Err(LinkError::Protocol(format!("路径归一化后为空：{relative}")));
    }
    Ok(out)
}

/// Windows 保留设备名：`CON`/`PRN`/`AUX`/`NUL`/`COM1-9`/`LPT1-9`，带扩展名也算
/// （`NUL.txt` 在 Win32 下仍解析成设备）。写进去的字节不会落到文件上。
fn is_reserved_device_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment);
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

fn write_inbox_file(
    inbox: &Path,
    relative: &str,
    data: &[u8],
    max_inbox_bytes: u64,
) -> Result<PathBuf, LinkError> {
    let root = inbox
        .canonicalize()
        .map_err(|error| LinkError::Io(format!("收件箱不可用：{error}")))?;
    let target = resolve_inbox_path(&root, relative)?;
    if let Ok(meta) = std::fs::symlink_metadata(&target)
        && crate::tools::is_reparse_point(&meta)
    {
        return Err(LinkError::Protocol(format!(
            "目标已是符号链接，拒绝写入：{relative}"
        )));
    }
    // 不覆盖：Windows 上 `A.txt` 与 `a.txt` 是同一个文件，覆盖等于让后到的对端
    // 静默改掉先到对端的投递。
    if target.exists() {
        return Err(LinkError::Protocol(format!(
            "目标已存在，拒绝覆盖：{relative}"
        )));
    }
    let used = inbox_usage(&root)?;
    if used.saturating_add(data.len() as u64) > max_inbox_bytes {
        return Err(LinkError::Protocol(format!(
            "收件箱已用 {used} 字节，本次 {} 字节会超过上限 {max_inbox_bytes}",
            data.len()
        )));
    }
    let parent = target
        .parent()
        .ok_or_else(|| LinkError::Protocol("目标没有父目录".to_owned()))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| LinkError::Io(format!("建目录失败：{error}")))?;
    let canonical_parent = parent
        .canonicalize()
        .map_err(|error| LinkError::Io(format!("解析父目录失败：{error}")))?;
    if !canonical_parent.starts_with(&root) {
        return Err(LinkError::Protocol(format!(
            "路径经符号链接逃出收件箱：{relative}"
        )));
    }
    std::fs::write(&target, data)
        .map_err(|error| LinkError::Io(format!("写 {} 失败：{error}", target.display())))?;
    Ok(target)
}

/// 收件箱当前占用字节数（不跟随符号链接）。
fn inbox_usage(root: &Path) -> Result<u64, LinkError> {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|error| LinkError::Io(format!("读收件箱 {} 失败：{error}", dir.display())))?;
        for entry in entries {
            let entry =
                entry.map_err(|error| LinkError::Io(format!("读收件箱条目失败：{error}")))?;
            let meta = std::fs::symlink_metadata(entry.path()).map_err(|error| {
                LinkError::Io(format!("读 {} 失败：{error}", entry.path().display()))
            })?;
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

fn read_inbox_file(inbox: &Path, relative: &str) -> Result<Vec<u8>, LinkError> {
    let root = inbox
        .canonicalize()
        .map_err(|error| LinkError::Io(format!("收件箱不可用：{error}")))?;
    let target = resolve_inbox_path(&root, relative)?;
    let canonical = target
        .canonicalize()
        .map_err(|error| LinkError::Io(format!("读 {} 失败：{error}", target.display())))?;
    if !canonical.starts_with(&root) {
        return Err(LinkError::Protocol(format!(
            "路径经符号链接逃出收件箱：{relative}"
        )));
    }
    let meta = std::fs::metadata(&canonical)
        .map_err(|error| LinkError::Io(format!("读 {} 失败：{error}", canonical.display())))?;
    if !meta.is_file() {
        return Err(LinkError::Protocol(format!("不是普通文件：{relative}")));
    }
    if meta.len() > MAX_TRANSFER_BYTES {
        return Err(LinkError::Protocol(format!(
            "文件 {} 字节，超过上限 {MAX_TRANSFER_BYTES}",
            meta.len()
        )));
    }
    std::fs::read(&canonical)
        .map_err(|error| LinkError::Io(format!("读 {} 失败：{error}", canonical.display())))
}

struct FrameReader {
    stream: TcpStream,
    buffer: Vec<u8>,
}

impl FrameReader {
    /// 超时必须设在**这个** socket 上：`try_clone` 出来的句柄不保证继承
    /// `SO_RCVTIMEO`，只在原句柄上设过一次，读路径可能拿到完全不同的超时。
    fn new(stream: TcpStream, timeout: Duration) -> Result<Self, LinkError> {
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|error| LinkError::Io(format!("设读超时失败：{error}")))?;
        Ok(Self {
            stream,
            buffer: Vec::new(),
        })
    }

    fn read_message<T: serde::de::DeserializeOwned>(&mut self) -> Result<T, LinkError> {
        loop {
            match trit_orch::decode_frame::<T>(&mut self.buffer) {
                Ok(Some(value)) => return Ok(value),
                Ok(None) => {}
                Err(error) => return Err(LinkError::Protocol(error.to_string())),
            }
            let mut chunk = [0u8; 8192];
            let read = self
                .stream
                .read(&mut chunk)
                .map_err(|error| LinkError::Io(format!("读帧失败：{error}")))?;
            if read == 0 {
                return Err(LinkError::Io("对端关闭了连接".to_owned()));
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }
}

fn send_message<T: Serialize>(stream: &mut TcpStream, value: &T) -> Result<(), LinkError> {
    let frame =
        trit_orch::encode_frame(value).map_err(|error| LinkError::Protocol(error.to_string()))?;
    stream
        .write_all(&frame)
        .map_err(|error| LinkError::Io(format!("写帧失败：{error}")))
}

/// 客户端 → 服务端方向的记录。
const DIRECTION_C2S: u8 = 1;
/// 服务端 → 客户端方向的记录。
const DIRECTION_S2C: u8 = 2;

/// 单条密文记录的长度上限（含认证标签）。
///
/// 记录必须整体解密，所以这个上限决定单次分配；它对齐 JSON 帧上限，
/// 不是对端能随意声明的长度。
const MAX_RECORD_BYTES: usize = trit_orch::MAX_FRAME_BYTES + 1024;

/// 大块数据按这个尺寸切记录：64 MiB 的传输不能整块进内存。
const CHUNK_BYTES: usize = 64 * 1024;

/// ChaCha20-Poly1305 的认证标签长度。
const RECORD_TAG_BYTES: usize = 16;

/// 生成一对临时 X25519 密钥，返回私钥与十六进制公钥。
fn ephemeral_keypair() -> Result<(EphemeralPrivateKey, String), LinkError> {
    let private = EphemeralPrivateKey::generate(&X25519, &SystemRandom::new())
        .map_err(|_| LinkError::Io("生成临时密钥失败".to_owned()))?;
    let public = private
        .compute_public_key()
        .map_err(|_| LinkError::Io("算临时公钥失败".to_owned()))?;
    Ok((private, crate::peer_identity::hex(public.as_ref())))
}

/// 从 ECDH 共享秘密派生两个方向的会话密钥。
///
/// `salt` 取签名文本的摘要：密钥与这次握手的身份、nonce 绑定，
/// 旧连接派生出的密钥换不到新连接上。
fn session_keys(shared: &[u8], salt: &[u8]) -> Result<(LessSafeKey, LessSafeKey), LinkError> {
    struct KeyLen;
    impl hkdf::KeyType for KeyLen {
        fn len(&self) -> usize {
            32
        }
    }
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(shared);
    let derive = |info: &[u8]| -> Result<LessSafeKey, LinkError> {
        let mut bytes = [0u8; 32];
        prk.expand(&[info], KeyLen)
            .and_then(|okm| okm.fill(&mut bytes))
            .map_err(|_| LinkError::Io("派生会话密钥失败".to_owned()))?;
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, &bytes)
            .map_err(|_| LinkError::Io("会话密钥长度不对".to_owned()))?;
        Ok(LessSafeKey::new(unbound))
    };
    Ok((
        derive(format!("{LINK_PROTOCOL} c2s").as_bytes())?,
        derive(format!("{LINK_PROTOCOL} s2c").as_bytes())?,
    ))
}

/// 握手收尾：算共享秘密并派生两个方向的密钥。
fn establish(
    private: EphemeralPrivateKey,
    peer_ephemeral: &str,
    text: &[u8],
) -> Result<(LessSafeKey, LessSafeKey), LinkError> {
    let peer_bytes = unhex(peer_ephemeral)
        .map_err(|error| LinkError::Protocol(format!("对端临时公钥不是合法十六进制：{error}")))?;
    let shared = agree_ephemeral(
        private,
        &UnparsedPublicKey::new(&X25519, &peer_bytes),
        |secret| secret.to_vec(),
    )
    .map_err(|_| LinkError::Rejected("临时密钥协商失败".to_owned()))?;
    let salt = digest::digest(&digest::SHA256, text);
    session_keys(&shared, salt.as_ref())
}

fn record_nonce(direction: u8, sequence: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[0] = direction;
    nonce[4..].copy_from_slice(&sequence.to_be_bytes());
    nonce
}

/// 附加认证数据：协议版本 + 方向 + 序号。
///
/// 序号进 AAD 之后，重排、截断、把记录挪到别处都会让认证失败；
/// 否则对端可以剪掉会话尾部的记录，而本机察觉不到。
fn record_aad(direction: u8, sequence: u64) -> Vec<u8> {
    let mut aad = Vec::with_capacity(LINK_PROTOCOL.len() + 9);
    aad.extend_from_slice(LINK_PROTOCOL.as_bytes());
    aad.push(direction);
    aad.extend_from_slice(&sequence.to_be_bytes());
    aad
}

fn next_sequence(sequence: &mut u64) -> Result<u64, LinkError> {
    let current = *sequence;
    *sequence = sequence
        .checked_add(1)
        .ok_or_else(|| LinkError::Protocol("会话序号用尽，断开".to_owned()))?;
    Ok(current)
}

struct SealedWriter {
    stream: TcpStream,
    key: LessSafeKey,
    direction: u8,
    sequence: u64,
}

impl SealedWriter {
    fn write_record(&mut self, plaintext: &[u8]) -> Result<(), LinkError> {
        if plaintext.len() + RECORD_TAG_BYTES > MAX_RECORD_BYTES {
            return Err(LinkError::Protocol(format!(
                "单条记录 {} 字节，超过上限 {MAX_RECORD_BYTES}",
                plaintext.len()
            )));
        }
        let sequence = next_sequence(&mut self.sequence)?;
        let mut record = plaintext.to_vec();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(record_nonce(self.direction, sequence)),
                Aad::from(record_aad(self.direction, sequence)),
                &mut record,
            )
            .map_err(|_| LinkError::Io("加密记录失败".to_owned()))?;
        self.stream
            .write_all(&(record.len() as u32).to_be_bytes())
            .map_err(|error| LinkError::Io(format!("写记录长度失败：{error}")))?;
        self.stream
            .write_all(&record)
            .map_err(|error| LinkError::Io(format!("写记录失败：{error}")))
    }
}

struct SealedReader {
    stream: TcpStream,
    buffer: Vec<u8>,
    key: LessSafeKey,
    direction: u8,
    sequence: u64,
}

impl SealedReader {
    /// 握手阶段已经读进缓冲的字节必须带过来：丢掉等于把对端先发的记录吞了。
    fn from_plain(plain: FrameReader, key: LessSafeKey, direction: u8) -> Self {
        Self {
            stream: plain.stream,
            buffer: plain.buffer,
            key,
            direction,
            sequence: 0,
        }
    }

    fn fill(&mut self, wanted: usize) -> Result<(), LinkError> {
        while self.buffer.len() < wanted {
            let mut chunk = [0u8; 8192];
            let read = self
                .stream
                .read(&mut chunk)
                .map_err(|error| LinkError::Io(format!("读记录失败：{error}")))?;
            if read == 0 {
                return Err(LinkError::Io("对端关闭了连接".to_owned()));
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
        Ok(())
    }

    fn read_record(&mut self) -> Result<Vec<u8>, LinkError> {
        self.fill(4)?;
        let len = u32::from_be_bytes([
            self.buffer[0],
            self.buffer[1],
            self.buffer[2],
            self.buffer[3],
        ]) as usize;
        if !(RECORD_TAG_BYTES..=MAX_RECORD_BYTES).contains(&len) {
            return Err(LinkError::Protocol(format!("密文记录长度非法：{len}")));
        }
        self.fill(4 + len)?;
        let mut record = self.buffer[4..4 + len].to_vec();
        self.buffer.drain(..4 + len);
        let sequence = next_sequence(&mut self.sequence)?;
        let opened = self
            .key
            .open_in_place(
                Nonce::assume_unique_for_key(record_nonce(self.direction, sequence)),
                Aad::from(record_aad(self.direction, sequence)),
                &mut record,
            )
            .map_err(|_| LinkError::Rejected("记录认证失败：内容被篡改或顺序被打乱".to_owned()))?
            .len();
        record.truncate(opened);
        Ok(record)
    }
}

/// 握手之后的会话通道：每一帧都加密，序号绑定方向与位置。
///
/// 握手帧本身是明文，但它们全被签名覆盖（含临时公钥）；会话密钥一旦派生出来，
/// 之后的帧就是密文——局域网里抓包的人既读不到内容，也改不动任何一条。
pub struct Session {
    reader: SealedReader,
    writer: SealedWriter,
}

impl Session {
    pub fn send<T: Serialize>(&mut self, value: &T) -> Result<(), LinkError> {
        let frame = trit_orch::encode_frame(value)
            .map_err(|error| LinkError::Protocol(error.to_string()))?;
        self.writer.write_record(&frame)
    }

    pub fn recv<T: serde::de::DeserializeOwned>(&mut self) -> Result<T, LinkError> {
        let mut buffer = self.reader.read_record()?;
        let value = match trit_orch::decode_frame::<T>(&mut buffer) {
            Ok(Some(value)) => value,
            Ok(None) => return Err(LinkError::Protocol("记录里的帧不完整".to_owned())),
            Err(error) => return Err(LinkError::Protocol(error.to_string())),
        };
        if !buffer.is_empty() {
            return Err(LinkError::Protocol("一条记录里有多余字节".to_owned()));
        }
        Ok(value)
    }

    /// 发送大块数据：按 `CHUNK_BYTES` 切记录，不整块进内存。
    pub fn send_bytes(&mut self, data: &[u8]) -> Result<(), LinkError> {
        for chunk in data.chunks(CHUNK_BYTES) {
            self.writer.write_record(chunk)?;
        }
        Ok(())
    }

    /// 接收 `len` 字节大块数据。
    pub fn recv_bytes(&mut self, len: u64) -> Result<Vec<u8>, LinkError> {
        if len > MAX_TRANSFER_BYTES {
            return Err(LinkError::Protocol(format!(
                "传输 {len} 字节，超过上限 {MAX_TRANSFER_BYTES}"
            )));
        }
        let mut out = Vec::new();
        while (out.len() as u64) < len {
            let record = self.reader.read_record()?;
            if record.is_empty() {
                return Err(LinkError::Protocol("数据分块为空".to_owned()));
            }
            if record.len() as u64 > len - out.len() as u64 {
                return Err(LinkError::Protocol("数据分块比声明的长度长".to_owned()));
            }
            out.extend_from_slice(&record);
        }
        Ok(out)
    }
}

/// 队列文件的进程间互斥：独占建一个 `<path>.lock`，拿不到就等。
///
/// 队列是「读-改-写」，不锁的话并发连接会互相覆盖掉对方的条目。
struct FileLock {
    path: PathBuf,
}

impl FileLock {
    fn acquire(target: &Path) -> Result<Self, LinkError> {
        let path = target.with_extension("lock");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                LinkError::Io(format!("建目录 {} 失败：{error}", parent.display()))
            })?;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if Instant::now() >= deadline {
                        return Err(LinkError::Io(format!("等锁 {} 超时", path.display())));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => {
                    return Err(LinkError::Io(format!(
                        "建锁 {} 失败：{error}",
                        path.display()
                    )));
                }
            }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// 待接受队列路径：与信任库同目录，文件名换后缀。
pub fn pending_path(trust_path: &Path) -> PathBuf {
    trust_path.with_extension("pending.json")
}

/// 把陌生对端记进待接受队列，CLI 的 `peer approve` 从这里取完整身份。
pub fn record_pending(trust_path: &Path, identity: &PeerIdentity) -> Result<(), LinkError> {
    let path = pending_path(trust_path);
    let _lock = FileLock::acquire(&path)?;
    let mut queue = load_pending(trust_path)?;
    if !queue
        .iter()
        .any(|item| item.fingerprint == identity.fingerprint)
    {
        queue.push(identity.clone());
    }
    write_pending(&path, &queue)
}

pub fn load_pending(trust_path: &Path) -> Result<Vec<PeerIdentity>, LinkError> {
    let path = pending_path(trust_path);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|error| LinkError::Protocol(format!("解析 {} 失败：{error}", path.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(LinkError::Io(format!(
            "读 {} 失败：{error}",
            path.display()
        ))),
    }
}

pub fn remove_pending(trust_path: &Path, fingerprint: &str) -> Result<bool, LinkError> {
    let _lock = FileLock::acquire(&pending_path(trust_path))?;
    let mut queue = load_pending(trust_path)?;
    let before = queue.len();
    queue.retain(|item| item.fingerprint != fingerprint);
    let removed = queue.len() != before;
    write_pending(&pending_path(trust_path), &queue)?;
    Ok(removed)
}

fn write_pending(path: &Path, queue: &[PeerIdentity]) -> Result<(), LinkError> {
    write_json_atomic(path, queue)
}

/// 原子写一个 JSON 队列文件：拒符号链接，先写临时文件再改名。
fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), LinkError> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && crate::tools::is_reparse_point(&meta)
    {
        return Err(LinkError::Protocol(format!(
            "{} 是符号链接，拒绝写入",
            path.display()
        )));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| LinkError::Io(format!("建目录 {} 失败：{error}", parent.display())))?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| LinkError::Protocol(format!("序列化 {} 失败：{error}", path.display())))?;
    bytes.push(b'\n');
    std::fs::write(&tmp, &bytes)
        .map_err(|error| LinkError::Io(format!("写 {} 失败：{error}", tmp.display())))?;
    std::fs::rename(&tmp, path).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        LinkError::Io(format!("改名到 {} 失败：{error}", path.display()))
    })
}

/// 操控请求队列路径：与信任库同目录，文件名换后缀。
pub fn control_path(trust_path: &Path) -> PathBuf {
    trust_path.with_extension("control.json")
}

pub fn load_control_requests(trust_path: &Path) -> Result<Vec<ControlRequest>, LinkError> {
    let path = control_path(trust_path);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|error| LinkError::Protocol(format!("解析 {} 失败：{error}", path.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(LinkError::Io(format!(
            "读 {} 失败：{error}",
            path.display()
        ))),
    }
}

fn record_control_request(trust_path: &Path, request: &ControlRequest) -> Result<(), LinkError> {
    let _lock = FileLock::acquire(&control_path(trust_path))?;
    let mut queue = load_control_requests(trust_path)?;
    queue.push(request.clone());
    write_json_atomic(&control_path(trust_path), &queue)
}

fn remove_control_request(trust_path: &Path, id: &str) -> Result<(), LinkError> {
    let _lock = FileLock::acquire(&control_path(trust_path))?;
    let mut queue = load_control_requests(trust_path)?;
    queue.retain(|item| item.id != id);
    write_json_atomic(&control_path(trust_path), &queue)
}

/// 本机批准或拒绝一条待批的操控请求。返回是否命中了这条请求。
pub fn decide_control_request(
    trust_path: &Path,
    id: &str,
    approve: bool,
) -> Result<bool, LinkError> {
    let _lock = FileLock::acquire(&control_path(trust_path))?;
    let mut queue = load_control_requests(trust_path)?;
    let Some(request) = queue.iter_mut().find(|item| item.id == id) else {
        return Ok(false);
    };
    if request.state != ControlState::Pending {
        return Ok(false);
    }
    request.state = if approve {
        ControlState::Approved
    } else {
        ControlState::Denied
    };
    write_json_atomic(&control_path(trust_path), &queue)?;
    Ok(true)
}

/// 展示给本机看的命令行文本，与沙箱实际拼给 `CreateProcessW` 的逐字一致。
#[cfg(windows)]
fn command_preview(program: &str, args: &[String]) -> String {
    crate::appcontainer::command_line_preview(program, args)
}

/// 非 Windows 没有沙箱，操控一定被拒；这里只保证通知文本能生成。
#[cfg(not(windows))]
fn command_preview(program: &str, args: &[String]) -> String {
    std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 在沙箱里执行并收回输出。
#[cfg(windows)]
fn run_control(
    workspace: &Path,
    program: &str,
    args: &[String],
) -> Result<(i32, Vec<u8>, Vec<u8>, bool), String> {
    let run = crate::appcontainer::run_captured(workspace, program, args)?;
    Ok((run.code, run.stdout, run.stderr, run.truncated))
}

/// 没有沙箱就拒绝执行：绝不退化成裸 `Command`。
#[cfg(not(windows))]
fn run_control(
    _workspace: &Path,
    _program: &str,
    _args: &[String],
) -> Result<(i32, Vec<u8>, Vec<u8>, bool), String> {
    Err("当前平台没有沙箱实现，拒绝远程操控".to_owned())
}

fn control_request_id(fingerprint: &str) -> Result<String, LinkError> {
    let mut bytes = [0u8; 8];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| LinkError::Io("生成请求号失败".to_owned()))?;
    let short = fingerprint
        .strip_prefix("SHA256:")
        .and_then(|rest| rest.get(..8))
        .unwrap_or("unknown");
    Ok(format!("{short}-{}", crate::peer_identity::hex(&bytes)))
}

/// 处理一条操控请求，返回要回给对端的帧。失败一律变成 `ok: false` 的结果帧，
/// 不拆连接——对端需要看到明确原因，而不是一条断掉的 socket。
fn handle_exec(
    config: &LinkConfig,
    identity: &PeerIdentity,
    program: &str,
    args: &[String],
) -> ServerMessage {
    let failed = |detail: String| ServerMessage::ExecResult {
        ok: false,
        detail,
        code: -1,
        stdout: Vec::new(),
        stderr: Vec::new(),
        truncated: false,
    };

    if !config.allow_control {
        return failed("本机没有开启远程操控".to_owned());
    }
    if program.trim().is_empty() {
        return failed("程序名为空".to_owned());
    }
    // 控制字符（含 NUL）一律拒绝：NUL 会让 `CreateProcessW` 截断真实命令行，而通知里
    // 显示的是完整文本——人批准的东西和实际执行的东西必须逐字一致。
    if program.chars().any(is_control_char)
        || args.iter().any(|arg| arg.chars().any(is_control_char))
    {
        return failed("命令行含控制字符，拒绝执行".to_owned());
    }
    if args.len() > MAX_CONTROL_ARGS {
        return failed(format!(
            "参数 {} 个，超过上限 {MAX_CONTROL_ARGS}",
            args.len()
        ));
    }
    let command = command_preview(program, args);
    let id = match control_request_id(&identity.fingerprint) {
        Ok(id) => id,
        Err(error) => return failed(error.to_string()),
    };
    let body = format!(
        "{}（{}）请求操控本机：\n{command}\n批准：trit-host peer control-approve {id}\n拒绝：trit-host peer control-deny {id}",
        identity.facts.hostname, identity.fingerprint
    );
    // 人批准的东西必须能被完整看到：通知正文放不下就拒绝执行。
    if body.chars().count() > peer_notify::BODY_MAX_CHARS {
        return failed(format!(
            "命令行太长，批准通知显示不全（正文上限 {} 字符），拒绝执行",
            peer_notify::BODY_MAX_CHARS
        ));
    }

    let request = ControlRequest {
        id: id.clone(),
        fingerprint: identity.fingerprint.clone(),
        hostname: identity.facts.hostname.clone(),
        program: program.to_owned(),
        args: args.to_vec(),
        state: ControlState::Pending,
        requested_at_unix: now_unix(),
    };
    if let Err(error) = record_control_request(&config.trust_path, &request) {
        return failed(error.to_string());
    }
    // 操控的审计线就是这条通知：发不出去就不执行。
    if let Err(error) = notify(config, "对端请求操控本机", &body) {
        let _ = remove_control_request(&config.trust_path, &id);
        return failed(format!("通知本机失败，拒绝执行：{error}"));
    }

    let decision = wait_for_control_decision(config, &id);
    let _ = remove_control_request(&config.trust_path, &id);
    match decision {
        Ok(ControlState::Approved) => run_control_request(config, identity, program, args),
        Ok(ControlState::Denied) => failed("本机拒绝了这条操控请求".to_owned()),
        Ok(ControlState::Pending) => failed("操控请求状态异常，未执行".to_owned()),
        Err(detail) => failed(detail),
    }
}

/// 轮询操控请求队列，直到本机做出决定或超时。
fn wait_for_control_decision(config: &LinkConfig, id: &str) -> Result<ControlState, String> {
    let deadline = Instant::now() + config.control_timeout;
    loop {
        let queue = load_control_requests(&config.trust_path).map_err(|error| error.to_string())?;
        match queue.iter().find(|item| item.id == id) {
            Some(request) if request.state != ControlState::Pending => return Ok(request.state),
            Some(_) => {}
            None => return Err("操控请求已从队列里消失，按未批准处理".to_owned()),
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "等待本机批准超时（{} 秒），未执行",
                config.control_timeout.as_secs()
            ));
        }
        std::thread::sleep(config.poll_interval);
    }
}

fn run_control_request(
    config: &LinkConfig,
    identity: &PeerIdentity,
    program: &str,
    args: &[String],
) -> ServerMessage {
    match run_control(&config.control_workspace, program, args) {
        Err(error) => {
            let _ = notify(
                config,
                "对端操控启动失败",
                &format!("{}：{error}", identity.facts.hostname),
            );
            ServerMessage::ExecResult {
                ok: false,
                detail: error,
                code: -1,
                stdout: Vec::new(),
                stderr: Vec::new(),
                truncated: false,
            }
        }
        Ok((code, stdout, stderr, truncated)) => {
            let _ = notify(
                config,
                "对端操控已执行",
                &format!(
                    "{} 的操控命令已执行，退出码 {code}",
                    identity.facts.hostname
                ),
            );
            ServerMessage::ExecResult {
                ok: true,
                detail: String::new(),
                code,
                stdout,
                stderr,
                truncated,
            }
        }
    }
}

/// 人工接受：把对端写进信任库。CLI 与测试都走这里。
pub fn approve_peer(trust_path: &Path, identity: &PeerIdentity) -> Result<(), LinkError> {
    let _lock = FileLock::acquire(trust_path)?;
    let mut store = TrustStore::load(trust_path).map_err(LinkError::Protocol)?;
    store.pair(identity, now_unix());
    store.save(trust_path).map_err(LinkError::Protocol)
}

/// 撤销信任。
pub fn revoke_peer(trust_path: &Path, fingerprint: &str) -> Result<bool, LinkError> {
    let _lock = FileLock::acquire(trust_path)?;
    let mut store = TrustStore::load(trust_path).map_err(LinkError::Protocol)?;
    let changed = store.revoke(fingerprint);
    store.save(trust_path).map_err(LinkError::Protocol)?;
    Ok(changed)
}

/// 服务端：处理一条已经接受进来的连接。
///
/// 握手与准入都在这里完成；通知在**不持有任何锁**的情况下发。
pub fn serve_connection(
    stream: TcpStream,
    config: &LinkConfig,
    local: &LocalIdentity,
) -> Result<(), LinkError> {
    let mut writer = stream
        .try_clone()
        .map_err(|error| LinkError::Io(format!("复制 socket 失败：{error}")))?;
    // 写超时必须设在**这个**句柄上：对端不读就能把写永久挂住。
    writer
        .set_write_timeout(Some(config.write_timeout))
        .map_err(|error| LinkError::Io(format!("设写超时失败：{error}")))?;
    let mut reader = FrameReader::new(stream, config.read_timeout)?;

    let (client_identity, client_nonce, client_ephemeral) =
        match reader.read_message::<ClientMessage>()? {
            ClientMessage::Hello {
                protocol,
                identity,
                nonce,
                ephemeral,
            } => {
                if protocol != LINK_PROTOCOL {
                    return Err(LinkError::Protocol(format!(
                        "协议版本不认识：{protocol}（期望 {LINK_PROTOCOL}）"
                    )));
                }
                if !identity.is_well_formed() {
                    return Err(LinkError::Protocol(
                        "对端自报身份不自洽：指纹与公钥不匹配".to_owned(),
                    ));
                }
                (identity, nonce, ephemeral)
            }
            other => {
                return Err(LinkError::Protocol(format!(
                    "第一条必须是 hello，收到 {other:?}"
                )));
            }
        };

    let server_nonce = random_nonce()?;
    let server_identity = local.identity();
    let (server_ephemeral_key, server_ephemeral) = ephemeral_keypair()?;
    send_message(
        &mut writer,
        &ServerMessage::Challenge {
            identity: server_identity.clone(),
            nonce: server_nonce.clone(),
            ephemeral: server_ephemeral.clone(),
        },
    )?;

    let text = transcript(
        &client_identity.fingerprint,
        &client_nonce,
        &client_ephemeral,
        &server_identity.fingerprint,
        &server_nonce,
        &server_ephemeral,
    );
    let client_signature = match reader.read_message::<ClientMessage>()? {
        ClientMessage::Auth { signature } => unhex(&signature)
            .map_err(|error| LinkError::Protocol(format!("签名不是合法十六进制：{error}")))?,
        other => {
            return Err(LinkError::Protocol(format!(
                "第二条必须是 auth，收到 {other:?}"
            )));
        }
    };
    let client_public_key = unhex(&client_identity.public_key)
        .map_err(|error| LinkError::Protocol(format!("公钥不是合法十六进制：{error}")))?;
    if !verify(&client_public_key, &text, &client_signature) {
        return Err(LinkError::Rejected("对端签名验不过".to_owned()));
    }

    let admission = decide_admission(config, &client_identity);
    let (admitted, reason) = match &admission {
        Ok(()) => (true, String::new()),
        Err(reason) => (false, reason.clone()),
    };
    let server_signature = crate::peer_identity::hex(&local.sign(&text));
    send_message(
        &mut writer,
        &ServerMessage::AuthResult {
            admitted,
            reason,
            signature: server_signature,
        },
    )?;
    admission.map_err(LinkError::Rejected)?;

    // 准入之后才派生会话密钥：密钥协商用的是握手里双方签过名的临时公钥。
    let (c2s, s2c) = establish(server_ephemeral_key, &client_ephemeral, &text)?;
    let mut session = Session {
        reader: SealedReader::from_plain(reader, c2s, DIRECTION_C2S),
        writer: SealedWriter {
            stream: writer,
            key: s2c,
            direction: DIRECTION_S2C,
            sequence: 0,
        },
    };
    serve_operations(&mut session, config, &client_identity)
}

/// 准入判定 + 通知。返回 `Ok(())` 表示放行。
fn decide_admission(config: &LinkConfig, identity: &PeerIdentity) -> Result<(), String> {
    let store = TrustStore::load(&config.trust_path)?;
    match store.admit(identity) {
        Admission::Trusted => notify(
            config,
            "已配对对端接入",
            &format!(
                "{}（指纹 {}）已连入。",
                identity.facts.summary(),
                identity.fingerprint
            ),
        ),
        Admission::NotifyOnly => {
            // 免同意路径上，通知就是唯一的审计线：发不出去就不能放行。
            notify(
                config,
                "陌生对端接入（免同意开关已开）",
                &format!(
                    "{}（指纹 {}）已连入。开关已开，本次未征求同意。",
                    identity.facts.summary(),
                    identity.fingerprint
                ),
            )
        }
        Admission::Denied(reason) => Err(reason),
        Admission::NeedsApproval => wait_for_approval(config, identity),
    }
}

/// 陌生对端：通知本机，并轮询信任库等人工接受。
fn wait_for_approval(config: &LinkConfig, identity: &PeerIdentity) -> Result<(), String> {
    // 待批准的连接单独限额：陌生对端不能靠「挂着等批准」把连接槽全占住。
    if config.pending.fetch_add(1, Ordering::SeqCst) >= config.max_pending {
        config.pending.fetch_sub(1, Ordering::SeqCst);
        return Err(format!(
            "同时等待人工接受的连接已达上限 {}，本次拒绝",
            config.max_pending
        ));
    }
    let _slot = PendingSlot(config.pending.clone());
    // 先入队再通知：通知里让本机跑 `peer approve <指纹>`，CLI 得能从队列里取到完整身份。
    record_pending(&config.trust_path, identity).map_err(|error| error.to_string())?;
    let _ = notify(
        config,
        "陌生对端请求接入",
        &format!(
            "{}（指纹 {}）请求接入。\n接受：trit-host peer approve {}",
            identity.facts.summary(),
            identity.fingerprint,
            identity.fingerprint
        ),
    );
    let deadline = Instant::now() + config.approval_timeout;
    let outcome = loop {
        let store = TrustStore::load(&config.trust_path)?;
        match store.admit(identity) {
            Admission::Trusted => break Ok(()),
            Admission::Denied(reason) => break Err(reason),
            Admission::NeedsApproval | Admission::NotifyOnly => {}
        }
        if Instant::now() >= deadline {
            break Err(format!(
                "等待本机接受超时（{} 秒），对端 {} 未被接受",
                config.approval_timeout.as_secs(),
                identity.fingerprint
            ));
        }
        std::thread::sleep(config.poll_interval);
    };
    // 无论接受还是拒绝都要出队，否则队列会一直留着这条已经作废的请求。
    let _ = remove_pending(&config.trust_path, &identity.fingerprint);
    if outcome.is_ok() {
        return notify(
            config,
            "已接受对端",
            &format!("{} 已配对，后续连接不再需要确认。", identity.facts.hostname),
        );
    }
    outcome
}

/// 待批准连接槽：离开作用域就还回去， panic 与提前返回都不会漏还。
struct PendingSlot(Arc<AtomicUsize>);

impl Drop for PendingSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn is_control_char(ch: char) -> bool {
    (ch as u32) < 0x20 || ch == '\u{7f}'
}

fn serve_operations(
    session: &mut Session,
    config: &LinkConfig,
    identity: &PeerIdentity,
) -> Result<(), LinkError> {
    let mut window_start = Instant::now();
    let mut ops_in_window: u32 = 0;
    loop {
        let message = session.recv::<ClientMessage>()?;
        // 每条操作都重查信任库：撤销必须能切断已经建立的会话，
        // 否则「先准入、再撤销」拦不住一条一直不发 Bye 的长连接。
        let store = TrustStore::load(&config.trust_path).map_err(LinkError::Protocol)?;
        if !store.admit(identity).is_admitted() {
            return Err(LinkError::Rejected(
                "对端信任已被撤销或不再受信，断开".to_owned(),
            ));
        }
        // 操作限速：通知是同步起的进程，不限速就能被对端当进程炸弹用。
        if window_start.elapsed() >= Duration::from_secs(60) {
            window_start = Instant::now();
            ops_in_window = 0;
        }
        ops_in_window += 1;
        if ops_in_window > config.max_ops_per_minute {
            return Err(LinkError::Rejected(format!(
                "操作超过每分钟 {} 次上限，断开",
                config.max_ops_per_minute
            )));
        }
        match message {
            ClientMessage::Push { path, len } => {
                if len > MAX_TRANSFER_BYTES {
                    return Err(LinkError::Protocol(format!(
                        "推送 {len} 字节，超过上限 {MAX_TRANSFER_BYTES}"
                    )));
                }
                let data = session.recv_bytes(len)?;
                let result = write_inbox_file(&config.inbox, &path, &data, config.max_inbox_bytes);
                // 审计线先于回执：通知发不出去就把刚落盘的数据撤掉，
                // 不留「数据在盘上、本机却不知道」的状态。
                let notified = notify(
                    config,
                    "收到对端数据",
                    &format!("{} 推送 {path}（{len} 字节）", identity.facts.hostname),
                );
                let (ok, detail) = match (&result, &notified) {
                    (Ok(_), Ok(())) => (true, "已落盘".to_owned()),
                    (Ok(target), Err(error)) => {
                        let _ = std::fs::remove_file(target);
                        (false, format!("通知本机失败，已撤回本次落盘：{error}"))
                    }
                    (Err(error), _) => (false, error.to_string()),
                };
                session.send(&ServerMessage::Ack { ok, detail })?;
            }
            ClientMessage::Pull { path } => match read_inbox_file(&config.inbox, &path) {
                Ok(data) => {
                    // 数据流出本机之前必须先有审计线：通知失败就不发。
                    if let Err(error) = notify(
                        config,
                        "对端取走数据",
                        &format!(
                            "{} 取走 {path}（{} 字节）",
                            identity.facts.hostname,
                            data.len()
                        ),
                    ) {
                        session.send(&ServerMessage::Data {
                            ok: false,
                            detail: format!("通知本机失败，拒绝发送：{error}"),
                            len: 0,
                        })?;
                        continue;
                    }
                    session.send(&ServerMessage::Data {
                        ok: true,
                        detail: String::new(),
                        len: data.len() as u64,
                    })?;
                    session.send_bytes(&data)?;
                }
                Err(error) => {
                    session.send(&ServerMessage::Data {
                        ok: false,
                        detail: error.to_string(),
                        len: 0,
                    })?;
                }
            },
            ClientMessage::Exec { program, args } => {
                let reply = handle_exec(config, identity, &program, &args);
                session.send(&reply)?;
            }
            ClientMessage::Bye => return Ok(()),
            ClientMessage::Hello { .. } | ClientMessage::Auth { .. } => {
                return Err(LinkError::Protocol("握手帧不能出现在会话阶段".to_owned()));
            }
        }
    }
}

/// 有界连接数的监听循环：超限直接拒绝，不排队、不 spawn。
pub struct PeerLinkServer {
    listener: TcpListener,
    config: Arc<LinkConfig>,
    local: Arc<LocalIdentity>,
    active: Arc<AtomicUsize>,
}

impl PeerLinkServer {
    pub fn bind(addr: &str, config: LinkConfig, local: LocalIdentity) -> Result<Self, LinkError> {
        let listener = TcpListener::bind(addr)
            .map_err(|error| LinkError::Io(format!("监听 {addr} 失败：{error}")))?;
        Ok(Self {
            listener,
            config: Arc::new(config),
            local: Arc::new(local),
            active: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn local_addr(&self) -> Result<std::net::SocketAddr, LinkError> {
        self.listener
            .local_addr()
            .map_err(|error| LinkError::Io(format!("读本地地址失败：{error}")))
    }

    /// 接受一条连接并处理；连接数已满时立即返回 `Ok(false)`。
    pub fn serve_one(&self) -> Result<bool, LinkError> {
        let (stream, _) = self
            .listener
            .accept()
            .map_err(|error| LinkError::Io(format!("accept 失败：{error}")))?;
        if self.active.load(Ordering::SeqCst) >= self.config.max_connections {
            drop(stream);
            return Ok(false);
        }
        self.active.fetch_add(1, Ordering::SeqCst);
        let result = serve_connection(stream, &self.config, &self.local);
        self.active.fetch_sub(1, Ordering::SeqCst);
        result.map(|()| true)
    }

    /// 监听循环：每条连接一条线程，连接数超限立即拒绝。
    ///
    /// 单线程串行处理会让一条连接堵死整条监听——停在待批准窗口的陌生对端、
    /// 写不出去的推送，都能拿一条连接换掉整条链路。
    pub fn serve_forever(self: &Arc<Self>) -> Result<(), LinkError> {
        // accept 的偶发失败（对端握手前就断开）不该让整条链路退出；
        // 但连续失败说明监听套接字本身坏了，必须停下报错，不能空转到刷屏。
        const MAX_CONSECUTIVE_ACCEPT_FAILURES: u32 = 10;
        let mut failures: u32 = 0;
        loop {
            let (stream, _) = match self.listener.accept() {
                Ok(accepted) => {
                    failures = 0;
                    accepted
                }
                Err(error) => {
                    failures += 1;
                    if failures >= MAX_CONSECUTIVE_ACCEPT_FAILURES {
                        return Err(LinkError::Io(format!(
                            "accept 连续失败 {failures} 次，停止监听：{error}"
                        )));
                    }
                    eprintln!("accept 失败（第 {failures} 次）：{error}");
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
            };
            if self.active.load(Ordering::SeqCst) >= self.config.max_connections {
                drop(stream);
                continue;
            }
            self.active.fetch_add(1, Ordering::SeqCst);
            let server = Arc::clone(self);
            let spawned = std::thread::Builder::new().spawn(move || {
                if let Err(error) = serve_connection(stream, &server.config, &server.local) {
                    eprintln!("链路错误：{error}");
                }
                server.active.fetch_sub(1, Ordering::SeqCst);
            });
            // 线程起不来时必须把名额还回去，否则一次失败就永久吃掉一个连接槽。
            if let Err(error) = spawned {
                self.active.fetch_sub(1, Ordering::SeqCst);
                eprintln!("起连接线程失败，已拒绝一条连接：{error}");
            }
        }
    }
}

/// 客户端握手：通过后返回服务端身份与加密会话。
///
/// 服务端必须在**本机信任库**里（`Trusted`）才继续：签名验得过只证明对面持有那把
/// 私钥，不证明那把私钥是本机配过对的；不核对信任库等于接受局域网里任何冒充者。
pub fn client_handshake(
    stream: TcpStream,
    local: &LocalIdentity,
    trust: &TrustStore,
    read_timeout: Duration,
) -> Result<(PeerIdentity, Session), LinkError> {
    let mut writer = stream
        .try_clone()
        .map_err(|error| LinkError::Io(format!("复制 socket 失败：{error}")))?;
    writer
        .set_write_timeout(Some(read_timeout))
        .map_err(|error| LinkError::Io(format!("设写超时失败：{error}")))?;
    let mut reader = FrameReader::new(
        stream
            .try_clone()
            .map_err(|error| LinkError::Io(format!("复制 socket 失败：{error}")))?,
        read_timeout,
    )?;

    let client_nonce = random_nonce()?;
    let identity = local.identity();
    let (client_ephemeral_key, client_ephemeral) = ephemeral_keypair()?;
    send_message(
        &mut writer,
        &ClientMessage::Hello {
            protocol: LINK_PROTOCOL.to_owned(),
            identity: identity.clone(),
            nonce: client_nonce.clone(),
            ephemeral: client_ephemeral.clone(),
        },
    )?;

    let (server_identity, server_nonce, server_ephemeral) =
        match reader.read_message::<ServerMessage>()? {
            ServerMessage::Challenge {
                identity,
                nonce,
                ephemeral,
            } => {
                if !identity.is_well_formed() {
                    return Err(LinkError::Protocol(
                        "服务端自报身份不自洽：指纹与公钥不匹配".to_owned(),
                    ));
                }
                (identity, nonce, ephemeral)
            }
            other => {
                return Err(LinkError::Protocol(format!(
                    "期望 challenge，收到 {other:?}"
                )));
            }
        };

    let text = transcript(
        &identity.fingerprint,
        &client_nonce,
        &client_ephemeral,
        &server_identity.fingerprint,
        &server_nonce,
        &server_ephemeral,
    );
    send_message(
        &mut writer,
        &ClientMessage::Auth {
            signature: crate::peer_identity::hex(&local.sign(&text)),
        },
    )?;

    match reader.read_message::<ServerMessage>()? {
        ServerMessage::AuthResult {
            admitted,
            reason,
            signature,
        } => {
            if !admitted {
                return Err(LinkError::Rejected(reason));
            }
            let server_public_key = unhex(&server_identity.public_key)
                .map_err(|error| LinkError::Protocol(format!("服务端公钥非法：{error}")))?;
            let signature = unhex(&signature)
                .map_err(|error| LinkError::Protocol(format!("服务端签名非法：{error}")))?;
            if !verify(&server_public_key, &text, &signature) {
                return Err(LinkError::Rejected("服务端签名验不过".to_owned()));
            }
            if !matches!(trust.admit(&server_identity), Admission::Trusted) {
                return Err(LinkError::Rejected(
                    "服务端不在本机信任库里，拒绝连接".to_owned(),
                ));
            }
            let (c2s, s2c) = establish(client_ephemeral_key, &server_ephemeral, &text)?;
            let session = Session {
                reader: SealedReader::from_plain(reader, s2c, DIRECTION_S2C),
                writer: SealedWriter {
                    stream: writer,
                    key: c2s,
                    direction: DIRECTION_C2S,
                    sequence: 0,
                },
            };
            Ok((server_identity, session))
        }
        ServerMessage::Pending { reason, .. } => Err(LinkError::Rejected(reason)),
        other => Err(LinkError::Protocol(format!(
            "期望 auth_result，收到 {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "trit-peer-link-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn config(root: &Path) -> LinkConfig {
        let mut config = LinkConfig::new(
            root.join("trust.json"),
            root.join("inbox"),
            root.join("control"),
        );
        config.approval_timeout = Duration::from_millis(300);
        config.poll_interval = Duration::from_millis(50);
        config.read_timeout = Duration::from_secs(5);
        // 测试不弹真通知：注入一个恒成功的通知程序，内容走环境变量。
        config.notify_command = Some(if cfg!(windows) {
            vec!["cmd".into(), "/c".into(), "exit".into(), "0".into()]
        } else {
            vec!["true".into()]
        });
        config
    }

    #[test]
    fn inbox_path_rejects_escapes() {
        let inbox = Path::new("/tmp/inbox");
        assert!(resolve_inbox_path(inbox, "a/b.txt").is_ok());
        assert!(resolve_inbox_path(inbox, "../outside.txt").is_err());
        assert!(resolve_inbox_path(inbox, "a/../../outside.txt").is_err());
        assert!(resolve_inbox_path(inbox, "/etc/passwd").is_err());
        assert!(resolve_inbox_path(inbox, "C:/Windows/system32").is_err());
        assert!(resolve_inbox_path(inbox, "  ").is_err());
        assert!(resolve_inbox_path(inbox, "./").is_err());
    }

    #[test]
    fn reserved_device_names_are_rejected() {
        let inbox = Path::new("/tmp/inbox");
        for bad in ["CON", "nul.txt", "com1", "a/PRN", "LPT9.log"] {
            assert!(resolve_inbox_path(inbox, bad).is_err(), "{bad} 应被拒绝");
        }
        assert!(resolve_inbox_path(inbox, "console.txt").is_ok());
        assert!(resolve_inbox_path(inbox, "com10.txt").is_ok());
    }

    #[test]
    fn inbox_refuses_overwrite_and_enforces_the_quota() {
        let root = temp_dir("quota");
        let inbox = root.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        assert!(write_inbox_file(&inbox, "a.txt", b"one", 1024).is_ok());
        assert!(write_inbox_file(&inbox, "a.txt", b"two", 1024).is_err());
        // Windows 上大小写不同也是同一个文件：同样不许静默覆盖。
        if cfg!(windows) {
            assert!(write_inbox_file(&inbox, "A.TXT", b"two", 1024).is_err());
        }
        // 已用 3 字节，再写 1024 就超配额。
        assert!(write_inbox_file(&inbox, "b.txt", &vec![0u8; 1024], 1024).is_err());
        assert_eq!(std::fs::read_to_string(inbox.join("a.txt")).unwrap(), "one");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 起一对已连接的 socket，两端各装一把会话密钥，服务端那半直接交给 `serve_operations`。
    fn operations_pair(
        config: &LinkConfig,
        identity: &PeerIdentity,
    ) -> (Session, std::thread::JoinHandle<Result<(), LinkError>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server_stream, _) = listener.accept().unwrap();

        let (client_key, client_public) = ephemeral_keypair().unwrap();
        let (server_key, server_public) = ephemeral_keypair().unwrap();
        let text = "trit 测试会话".as_bytes().to_vec();
        let (client_c2s, client_s2c) = establish(client_key, &server_public, &text).unwrap();
        let (server_c2s, server_s2c) = establish(server_key, &client_public, &text).unwrap();

        let server_writer = server_stream.try_clone().unwrap();
        server_writer
            .set_write_timeout(Some(config.write_timeout))
            .unwrap();
        let mut server_session = Session {
            reader: SealedReader::from_plain(
                FrameReader::new(server_stream, config.read_timeout).unwrap(),
                server_c2s,
                DIRECTION_C2S,
            ),
            writer: SealedWriter {
                stream: server_writer,
                key: server_s2c,
                direction: DIRECTION_S2C,
                sequence: 0,
            },
        };
        let server_config = config.clone();
        let identity = identity.clone();
        let handle = std::thread::spawn(move || {
            serve_operations(&mut server_session, &server_config, &identity)
        });

        let client_writer = client.try_clone().unwrap();
        client_writer
            .set_write_timeout(Some(config.read_timeout))
            .unwrap();
        let client_session = Session {
            reader: SealedReader::from_plain(
                FrameReader::new(client, config.read_timeout).unwrap(),
                client_s2c,
                DIRECTION_S2C,
            ),
            writer: SealedWriter {
                stream: client_writer,
                key: client_c2s,
                direction: DIRECTION_C2S,
                sequence: 0,
            },
        };
        (client_session, handle)
    }

    fn paired_peer(root: &Path) -> (LinkConfig, PeerIdentity) {
        let config = config(root);
        std::fs::create_dir_all(&config.inbox).unwrap();
        let (client_identity, _) = LocalIdentity::generate().unwrap();
        let peer = client_identity.identity();
        let mut store = TrustStore::default();
        store.pair(&peer, 1);
        store.save(&config.trust_path).unwrap();
        (config, peer)
    }

    #[test]
    fn data_neither_lands_nor_leaves_without_a_notification() {
        let root = temp_dir("notify-fail");
        let (mut config, peer) = paired_peer(&root);
        config.notify_command = Some(if cfg!(windows) {
            vec!["cmd".into(), "/c".into(), "exit".into(), "1".into()]
        } else {
            vec!["false".into()]
        });
        std::fs::write(config.inbox.join("out.txt"), "secret").unwrap();

        let (mut session, handle) = operations_pair(&config, &peer);

        // 推：通知失败必须撤回落盘，不留「数据在盘上、本机却不知道」。
        session
            .send(&ClientMessage::Push {
                path: "in.txt".into(),
                len: 5,
            })
            .unwrap();
        session.send_bytes(b"hello").unwrap();
        match session.recv::<ServerMessage>().unwrap() {
            ServerMessage::Ack { ok, detail } => {
                assert!(!ok, "通知失败还回 ok：{detail}");
                assert!(detail.contains("通知"), "{detail}");
            }
            other => panic!("期望 ack，收到 {other:?}"),
        }
        assert!(
            !config.inbox.join("in.txt").exists(),
            "通知失败却把数据留在了盘上"
        );

        // 取：通知失败必须拒绝发送。
        session
            .send(&ClientMessage::Pull {
                path: "out.txt".into(),
            })
            .unwrap();
        match session.recv::<ServerMessage>().unwrap() {
            ServerMessage::Data { ok, detail, .. } => {
                assert!(!ok, "通知失败还发数据：{detail}");
                assert!(detail.contains("通知"), "{detail}");
            }
            other => panic!("期望 data，收到 {other:?}"),
        }
        session.send(&ClientMessage::Bye).unwrap();
        assert!(handle.join().unwrap().is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn revocation_cuts_an_established_session() {
        let root = temp_dir("revoke");
        let (config, peer) = paired_peer(&root);
        let (mut session, handle) = operations_pair(&config, &peer);
        assert!(revoke_peer(&config.trust_path, &peer.fingerprint).unwrap());
        session
            .send(&ClientMessage::Pull {
                path: "whatever.txt".into(),
            })
            .unwrap();
        assert!(session.recv::<ServerMessage>().is_err(), "撤销后仍应断开");
        assert!(handle.join().unwrap().is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn operations_are_rate_limited() {
        let root = temp_dir("rate");
        let (mut config, peer) = paired_peer(&root);
        config.max_ops_per_minute = 1;
        let (mut session, handle) = operations_pair(&config, &peer);
        session
            .send(&ClientMessage::Pull {
                path: "missing.txt".into(),
            })
            .unwrap();
        assert!(
            session.recv::<ServerMessage>().is_ok(),
            "第一条操作应当被处理"
        );
        session
            .send(&ClientMessage::Pull {
                path: "missing.txt".into(),
            })
            .unwrap();
        assert!(session.recv::<ServerMessage>().is_err(), "超过限速必须断开");
        assert!(handle.join().unwrap().is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tampered_records_are_rejected() {
        let root = temp_dir("tamper");
        let (config, peer) = paired_peer(&root);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server_stream, _) = listener.accept().unwrap();
        let (client_key, client_public) = ephemeral_keypair().unwrap();
        let (server_key, server_public) = ephemeral_keypair().unwrap();
        let text = "trit 测试会话".as_bytes().to_vec();
        let (client_c2s, _) = establish(client_key, &server_public, &text).unwrap();
        let (server_c2s, server_s2c) = establish(server_key, &client_public, &text).unwrap();

        let server_writer = server_stream.try_clone().unwrap();
        server_writer
            .set_write_timeout(Some(config.write_timeout))
            .unwrap();
        let mut server_session = Session {
            reader: SealedReader::from_plain(
                FrameReader::new(server_stream, config.read_timeout).unwrap(),
                server_c2s,
                DIRECTION_C2S,
            ),
            writer: SealedWriter {
                stream: server_writer,
                key: server_s2c,
                direction: DIRECTION_S2C,
                sequence: 0,
            },
        };
        let server_config = config.clone();
        let identity = peer.clone();
        let handle = std::thread::spawn(move || {
            serve_operations(&mut server_session, &server_config, &identity)
        });

        // 手工写一条记录，然后把密文中间的一个字节翻掉。
        let mut writer = client.try_clone().unwrap();
        writer.set_write_timeout(Some(config.read_timeout)).unwrap();
        let frame = trit_orch::encode_frame(&ClientMessage::Pull {
            path: "whatever.txt".into(),
        })
        .unwrap();
        let mut record = frame.clone();
        client_c2s
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(record_nonce(DIRECTION_C2S, 0)),
                Aad::from(record_aad(DIRECTION_C2S, 0)),
                &mut record,
            )
            .unwrap();
        let flipped = record.len() / 2;
        record[flipped] ^= 0x01;
        writer
            .write_all(&(record.len() as u32).to_be_bytes())
            .unwrap();
        writer.write_all(&record).unwrap();

        let error = handle.join().unwrap().unwrap_err();
        assert!(
            matches!(&error, LinkError::Rejected(reason) if reason.contains("认证失败")),
            "{error}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn client_refuses_a_server_it_never_paired() {
        let root = temp_dir("untrusted-server");
        let (config, peer) = paired_peer(&root);
        let (server_identity, _) = LocalIdentity::generate().unwrap();
        let (client_identity, _) = LocalIdentity::generate().unwrap();
        let mut store = TrustStore::default();
        store.pair(&client_identity.identity(), 1);
        store.save(&config.trust_path).unwrap();
        let server = PeerLinkServer::bind("127.0.0.1:0", config.clone(), server_identity).unwrap();
        let addr = server.local_addr().unwrap();
        let handle = std::thread::spawn(move || server.serve_one());
        let stream = TcpStream::connect(addr).unwrap();
        // 客户端信任库里没有服务端：签名验得过也不够。
        let error = match client_handshake(
            stream,
            &client_identity,
            &TrustStore::default(),
            Duration::from_secs(5),
        ) {
            Ok(_) => panic!("没配对的服务端不该握手成功"),
            Err(error) => error,
        };
        assert!(
            matches!(&error, LinkError::Rejected(reason) if reason.contains("信任库")),
            "{error}"
        );
        let _ = handle.join();
        let _ = peer;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pending_approval_slots_are_capped() {
        let root = temp_dir("pending-cap");
        let (mut config, peer) = paired_peer(&root);
        config.max_pending = 0;
        let error = wait_for_approval(&config, &peer).unwrap_err();
        assert!(error.contains("上限"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn control_command_with_control_characters_is_refused() {
        let root = temp_dir("control-char");
        let (mut config, peer) = paired_peer(&root);
        config.allow_control = true;
        let reply = handle_exec(&config, &peer, "cmd", &["a\u{0}b".to_owned()]);
        match reply {
            ServerMessage::ExecResult { ok, detail, .. } => {
                assert!(!ok);
                assert!(detail.contains("控制字符"), "{detail}");
            }
            other => panic!("期望 exec_result，收到 {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn transcript_binds_both_nonces_and_both_fingerprints() {
        let base = transcript("cf", "cn", "ce", "sf", "sn", "se");
        assert_ne!(base, transcript("cf", "cn2", "ce", "sf", "sn", "se"));
        assert_ne!(base, transcript("cf", "cn", "ce", "sf", "sn2", "se"));
        assert_ne!(base, transcript("cf2", "cn", "ce", "sf", "sn", "se"));
        assert_ne!(base, transcript("cf", "cn", "ce", "sf2", "sn", "se"));
        // 临时公钥必须也在里面：换掉它就能对两端各算一把密钥。
        assert_ne!(base, transcript("cf", "cn", "ce2", "sf", "sn", "se"));
        assert_ne!(base, transcript("cf", "cn", "ce", "sf", "sn", "se2"));
    }

    #[test]
    fn paired_peer_completes_handshake_and_transfers_data() {
        let root = temp_dir("paired");
        let config = config(&root);
        std::fs::create_dir_all(&config.inbox).unwrap();
        let (server_identity, _) = LocalIdentity::generate().unwrap();
        let (client_identity, _) = LocalIdentity::generate().unwrap();

        // 预先配对，模拟「配对一次，永久信任」。
        let mut store = TrustStore::default();
        store.pair(&client_identity.identity(), 1);
        store.save(&config.trust_path).unwrap();

        let server_peer = server_identity.identity();
        let mut client_trust = TrustStore::default();
        client_trust.pair(&server_peer, 1);

        let server = PeerLinkServer::bind("127.0.0.1:0", config.clone(), server_identity).unwrap();
        let addr = server.local_addr().unwrap();
        let handle = std::thread::spawn(move || server.serve_one());

        let stream = TcpStream::connect(addr).unwrap();
        let (seen, mut session) = client_handshake(
            stream,
            &client_identity,
            &client_trust,
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(seen.is_well_formed());

        session
            .send(&ClientMessage::Push {
                path: "dir/a.txt".into(),
                len: 5,
            })
            .unwrap();
        session.send_bytes(b"hello").unwrap();
        match session.recv::<ServerMessage>().unwrap() {
            ServerMessage::Ack { ok, detail } => assert!(ok, "{detail}"),
            other => panic!("期望 ack，收到 {other:?}"),
        }

        // 大块数据要跨多条记录：确认分块收发是通的。
        let big = vec![b'x'; CHUNK_BYTES * 2 + 17];
        session
            .send(&ClientMessage::Push {
                path: "big.bin".into(),
                len: big.len() as u64,
            })
            .unwrap();
        session.send_bytes(&big).unwrap();
        match session.recv::<ServerMessage>().unwrap() {
            ServerMessage::Ack { ok, detail } => assert!(ok, "{detail}"),
            other => panic!("期望 ack，收到 {other:?}"),
        }
        assert_eq!(std::fs::read(config.inbox.join("big.bin")).unwrap(), big);

        session.send(&ClientMessage::Bye).unwrap();
        assert!(handle.join().unwrap().unwrap());

        assert_eq!(
            std::fs::read_to_string(config.inbox.join("dir/a.txt")).unwrap(),
            "hello"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn approving_a_pending_peer_lets_the_handshake_through() {
        let root = temp_dir("approve");
        let mut config = config(&root);
        // 留足时间给「人工」接受。
        config.approval_timeout = Duration::from_secs(10);
        std::fs::create_dir_all(&config.inbox).unwrap();
        let (server_identity, _) = LocalIdentity::generate().unwrap();
        let (client_identity, _) = LocalIdentity::generate().unwrap();

        let server_peer = server_identity.identity();
        let mut client_trust = TrustStore::default();
        client_trust.pair(&server_peer, 1);

        let server = PeerLinkServer::bind("127.0.0.1:0", config.clone(), server_identity).unwrap();
        let addr = server.local_addr().unwrap();
        let handle = std::thread::spawn(move || server.serve_one());

        // 模拟本机的人：看到通知后跑 `peer approve`。
        let trust_path = config.trust_path.clone();
        let approver = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let pending = load_pending(&trust_path).unwrap();
                if let Some(identity) = pending.first() {
                    approve_peer(&trust_path, identity).unwrap();
                    return;
                }
                assert!(Instant::now() < deadline, "待接受队列一直没出现请求");
                std::thread::sleep(Duration::from_millis(20));
            }
        });

        let stream = TcpStream::connect(addr).unwrap();
        let (seen, mut session) = client_handshake(
            stream,
            &client_identity,
            &client_trust,
            Duration::from_secs(15),
        )
        .unwrap();
        assert!(seen.is_well_formed());
        approver.join().unwrap();
        // 握手后服务端在等下一条操作；不发 Bye 它会读到超时。
        session.send(&ClientMessage::Bye).unwrap();
        assert!(handle.join().unwrap().unwrap());

        // 接受后必须落成永久信任，且请求已出队。
        let store = TrustStore::load(&config.trust_path).unwrap();
        assert_eq!(store.admit(&client_identity.identity()), Admission::Trusted);
        assert!(load_pending(&config.trust_path).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_peer_is_rejected_after_the_approval_window() {
        let root = temp_dir("unknown");
        let config = config(&root);
        std::fs::create_dir_all(&config.inbox).unwrap();
        let (server_identity, _) = LocalIdentity::generate().unwrap();
        let (client_identity, _) = LocalIdentity::generate().unwrap();

        let server_peer = server_identity.identity();
        let mut client_trust = TrustStore::default();
        client_trust.pair(&server_peer, 1);

        let server = PeerLinkServer::bind("127.0.0.1:0", config.clone(), server_identity).unwrap();
        let addr = server.local_addr().unwrap();
        let handle = std::thread::spawn(move || server.serve_one());

        let stream = TcpStream::connect(addr).unwrap();
        let error = match client_handshake(
            stream,
            &client_identity,
            &client_trust,
            Duration::from_secs(10),
        ) {
            Ok(_) => panic!("没人接受时不该握手成功"),
            Err(error) => error,
        };
        assert!(
            matches!(&error, LinkError::Rejected(reason) if reason.contains("超时")),
            "{error}"
        );
        // 没人接受，信任库必须还是空的。
        assert!(
            TrustStore::load(&config.trust_path)
                .unwrap()
                .peers
                .is_empty()
        );
        let _ = handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn forged_signature_is_rejected() {
        let root = temp_dir("forged");
        let config = config(&root);
        std::fs::create_dir_all(&config.inbox).unwrap();
        let (server_identity, _) = LocalIdentity::generate().unwrap();
        let (client_identity, _) = LocalIdentity::generate().unwrap();
        let mut store = TrustStore::default();
        store.pair(&client_identity.identity(), 1);
        store.save(&config.trust_path).unwrap();

        let server = PeerLinkServer::bind("127.0.0.1:0", config, server_identity).unwrap();
        let addr = server.local_addr().unwrap();
        let handle = std::thread::spawn(move || server.serve_one());

        let stream = TcpStream::connect(addr).unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader =
            FrameReader::new(stream.try_clone().unwrap(), Duration::from_secs(5)).unwrap();
        send_message(
            &mut writer,
            &ClientMessage::Hello {
                protocol: LINK_PROTOCOL.to_owned(),
                identity: client_identity.identity(),
                nonce: random_nonce().unwrap(),
                ephemeral: "00".repeat(32),
            },
        )
        .unwrap();
        let _ = reader.read_message::<ServerMessage>().unwrap();
        // 用自己的私钥签，但签的是别的内容：必须验不过。
        send_message(
            &mut writer,
            &ClientMessage::Auth {
                signature: crate::peer_identity::hex(&client_identity.sign("别的内容".as_bytes())),
            },
        )
        .unwrap();
        let server_result = handle.join().unwrap();
        assert!(server_result.is_err(), "伪造签名必须被拒");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn identity_whose_fingerprint_does_not_match_its_key_is_rejected() {
        let root = temp_dir("mismatch");
        let config = config(&root);
        std::fs::create_dir_all(&config.inbox).unwrap();
        let (server_identity, _) = LocalIdentity::generate().unwrap();
        let (client_identity, _) = LocalIdentity::generate().unwrap();
        let (victim, _) = LocalIdentity::generate().unwrap();

        let server = PeerLinkServer::bind("127.0.0.1:0", config, server_identity).unwrap();
        let addr = server.local_addr().unwrap();
        let handle = std::thread::spawn(move || server.serve_one());

        let stream = TcpStream::connect(addr).unwrap();
        let mut forged = client_identity.identity();
        // 拿自己的公钥，挂着别人的指纹，想在通知里显示成已配对的机器。
        forged.fingerprint = victim.fingerprint().to_owned();
        let mut writer = stream.try_clone().unwrap();
        send_message(
            &mut writer,
            &ClientMessage::Hello {
                protocol: LINK_PROTOCOL.to_owned(),
                identity: forged,
                nonce: random_nonce().unwrap(),
                ephemeral: "00".repeat(32),
            },
        )
        .unwrap();
        assert!(handle.join().unwrap().is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pull_cannot_escape_the_inbox() {
        let root = temp_dir("pull");
        let inbox = root.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::write(root.join("secret.txt"), "secret").unwrap();
        assert!(read_inbox_file(&inbox, "../secret.txt").is_err());
        assert!(read_inbox_file(&inbox, "/etc/hostname").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    struct LiveSession {
        handle: std::thread::JoinHandle<Result<bool, LinkError>>,
        session: Session,
    }

    /// 起一条已配对的会话：握手已完成，服务端在等操作。
    #[cfg(windows)]
    fn start_paired_session(config: LinkConfig) -> LiveSession {
        std::fs::create_dir_all(&config.inbox).unwrap();
        std::fs::create_dir_all(&config.control_workspace).unwrap();
        let (server_identity, _) = LocalIdentity::generate().unwrap();
        let (client_identity, _) = LocalIdentity::generate().unwrap();
        let mut store = TrustStore::default();
        store.pair(&client_identity.identity(), 1);
        store.save(&config.trust_path).unwrap();
        let server_peer = server_identity.identity();
        let mut client_trust = TrustStore::default();
        client_trust.pair(&server_peer, 1);
        let server = PeerLinkServer::bind("127.0.0.1:0", config, server_identity).unwrap();
        let addr = server.local_addr().unwrap();
        let handle = std::thread::spawn(move || server.serve_one());
        let stream = TcpStream::connect(addr).unwrap();
        let (seen, session) = client_handshake(
            stream,
            &client_identity,
            &client_trust,
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(seen.is_well_formed());
        LiveSession { handle, session }
    }

    #[cfg(windows)]
    fn exec(live: &mut LiveSession, program: &str, args: &[&str]) -> ServerMessage {
        live.session
            .send(&ClientMessage::Exec {
                program: program.to_owned(),
                args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            })
            .unwrap();
        live.session.recv::<ServerMessage>().unwrap()
    }

    #[cfg(windows)]
    fn finish(mut live: LiveSession) {
        live.session.send(&ClientMessage::Bye).unwrap();
        assert!(live.handle.join().unwrap().unwrap());
    }

    fn exec_result(reply: ServerMessage) -> (bool, String, i32, Vec<u8>) {
        match reply {
            ServerMessage::ExecResult {
                ok,
                detail,
                code,
                stdout,
                ..
            } => (ok, detail, code, stdout),
            other => panic!("期望 exec_result，收到 {other:?}"),
        }
    }

    #[test]
    fn control_is_refused_unless_the_host_enabled_it() {
        let root = temp_dir("control-off");
        let config = config(&root);
        std::fs::create_dir_all(&config.control_workspace).unwrap();
        let (identity, _) = LocalIdentity::generate().unwrap();
        let reply = handle_exec(
            &config,
            &identity.identity(),
            "cmd",
            &["/C".into(), "echo hi".into()],
        );
        let (ok, detail, _, _) = exec_result(reply);
        assert!(!ok, "{detail}");
        assert!(detail.contains("没有开启远程操控"), "{detail}");
        // 请求不该进队列：连通知都不必发。
        assert!(
            load_control_requests(&config.trust_path)
                .unwrap()
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn control_waits_for_approval_even_from_a_paired_peer() {
        let root = temp_dir("control-approval");
        let mut config = config(&root);
        config.allow_control = true;
        config.control_timeout = Duration::from_millis(300);
        std::fs::create_dir_all(&config.control_workspace).unwrap();
        let (identity, _) = LocalIdentity::generate().unwrap();
        let mut store = TrustStore::default();
        store.pair(&identity.identity(), 1);
        store.save(&config.trust_path).unwrap();

        let reply = handle_exec(
            &config,
            &identity.identity(),
            "cmd",
            &["/C".into(), concat!("echo hi ", "> out.txt").into()],
        );
        let (ok, detail, _, _) = exec_result(reply);
        assert!(!ok, "{detail}");
        assert!(detail.contains("超时"), "{detail}");
        // 没批准就不能留下任何执行痕迹，队列也不能残留。
        assert!(!config.control_workspace.join("out.txt").exists());
        assert!(
            load_control_requests(&config.trust_path)
                .unwrap()
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn control_is_refused_when_the_notification_cannot_be_delivered() {
        let root = temp_dir("control-notify");
        let mut config = config(&root);
        config.allow_control = true;
        config.notify_command = Some(if cfg!(windows) {
            vec!["cmd".into(), "/c".into(), "exit".into(), "1".into()]
        } else {
            vec!["false".into()]
        });
        std::fs::create_dir_all(&config.control_workspace).unwrap();
        let (identity, _) = LocalIdentity::generate().unwrap();

        let reply = handle_exec(
            &config,
            &identity.identity(),
            "cmd",
            &["/C".into(), concat!("echo hi ", "> out.txt").into()],
        );
        let (ok, detail, _, _) = exec_result(reply);
        assert!(!ok, "{detail}");
        assert!(detail.contains("通知本机失败"), "{detail}");
        assert!(!config.control_workspace.join("out.txt").exists());
        assert!(
            load_control_requests(&config.trust_path)
                .unwrap()
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn control_command_too_long_to_show_in_full_is_refused() {
        let root = temp_dir("control-long");
        let mut config = config(&root);
        config.allow_control = true;
        std::fs::create_dir_all(&config.control_workspace).unwrap();
        let (identity, _) = LocalIdentity::generate().unwrap();

        let reply = handle_exec(
            &config,
            &identity.identity(),
            "cmd",
            &["/C".into(), "x".repeat(600)],
        );
        let (ok, detail, _, _) = exec_result(reply);
        assert!(!ok, "{detail}");
        assert!(detail.contains("显示不全"), "{detail}");
        assert!(
            load_control_requests(&config.trust_path)
                .unwrap()
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn control_argument_count_is_capped() {
        let root = temp_dir("control-args");
        let mut config = config(&root);
        config.allow_control = true;
        std::fs::create_dir_all(&config.control_workspace).unwrap();
        let (identity, _) = LocalIdentity::generate().unwrap();

        let args: Vec<String> = (0..MAX_CONTROL_ARGS + 1).map(|_| "a".to_owned()).collect();
        let reply = handle_exec(&config, &identity.identity(), "cmd", &args);
        let (ok, detail, _, _) = exec_result(reply);
        assert!(!ok, "{detail}");
        assert!(detail.contains("超过上限"), "{detail}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn approved_control_runs_in_the_sandbox_and_returns_output() {
        let root = temp_dir("control-approved");
        let mut config = config(&root);
        config.allow_control = true;
        config.control_timeout = Duration::from_secs(30);
        let trust_path = config.trust_path.clone();
        let workspace = config.control_workspace.clone();

        let mut session = start_paired_session(config);
        let approver_path = trust_path.clone();
        let approver = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let queue = load_control_requests(&approver_path).unwrap();
                if let Some(request) = queue
                    .iter()
                    .find(|item| item.state == ControlState::Pending)
                {
                    assert!(decide_control_request(&approver_path, &request.id, true).unwrap());
                    return;
                }
                assert!(Instant::now() < deadline, "操控请求一直没出现");
                std::thread::sleep(Duration::from_millis(20));
            }
        });

        let reply = exec(
            &mut session,
            "cmd",
            &["/C", concat!("echo hi ", "> out.txt ", "& echo done")],
        );
        approver.join().unwrap();
        let (ok, detail, code, stdout) = exec_result(reply);
        assert!(ok, "{detail}");
        assert_eq!(code, 0);
        assert!(
            String::from_utf8_lossy(&stdout).contains("done"),
            "对端没拿到输出"
        );
        finish(session);

        assert_eq!(
            std::fs::read_to_string(workspace.join("out.txt"))
                .unwrap()
                .trim(),
            "hi"
        );
        assert!(load_control_requests(&trust_path).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn approved_control_still_cannot_write_outside_the_control_workspace() {
        let root = temp_dir("control-escape");
        let mut config = config(&root);
        config.allow_control = true;
        config.control_timeout = Duration::from_secs(30);
        let trust_path = config.trust_path.clone();

        let mut session = start_paired_session(config);
        let escape = format!(
            "C:\\Windows\\Temp\\trit-peer-control-{}.txt",
            std::process::id()
        );
        let _ = std::fs::remove_file(&escape);
        let approver = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let queue = load_control_requests(&trust_path).unwrap();
                if let Some(request) = queue
                    .iter()
                    .find(|item| item.state == ControlState::Pending)
                {
                    assert!(decide_control_request(&trust_path, &request.id, true).unwrap());
                    return;
                }
                assert!(Instant::now() < deadline, "操控请求一直没出现");
                std::thread::sleep(Duration::from_millis(20));
            }
        });

        let reply = exec(&mut session, "cmd", &["/C", &format!("echo x > {escape}")]);
        approver.join().unwrap();
        let (ok, detail, _, _) = exec_result(reply);
        assert!(ok, "{detail}");
        finish(session);
        assert!(
            !std::path::Path::new(&escape).exists(),
            "远程操控把沙箱写穿了"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn denied_control_does_not_run() {
        let root = temp_dir("control-denied");
        let mut config = config(&root);
        config.allow_control = true;
        config.control_timeout = Duration::from_secs(30);
        let trust_path = config.trust_path.clone();
        let workspace = config.control_workspace.clone();

        let mut session = start_paired_session(config);
        let denier = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let queue = load_control_requests(&trust_path).unwrap();
                if let Some(request) = queue
                    .iter()
                    .find(|item| item.state == ControlState::Pending)
                {
                    assert!(decide_control_request(&trust_path, &request.id, false).unwrap());
                    return;
                }
                assert!(Instant::now() < deadline, "操控请求一直没出现");
                std::thread::sleep(Duration::from_millis(20));
            }
        });

        let reply = exec(
            &mut session,
            "cmd",
            &["/C", concat!("echo hi ", "> out.txt")],
        );
        denier.join().unwrap();
        let (ok, detail, _, _) = exec_result(reply);
        assert!(!ok, "{detail}");
        assert!(detail.contains("拒绝"), "{detail}");
        finish(session);
        assert!(!workspace.join("out.txt").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
