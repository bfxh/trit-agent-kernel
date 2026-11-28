//! 端口级零停机桥接。
//!
//! 前端监听口由 bridge 持有，跨后端进程重启保持打开；新连接在后端不可达时
//! 在超时窗口内重试，而不是立刻收到 connection refused。已建立的连接仍会随
//! 后端进程退出而断开——这不是内核级 FD 交接或连接迁移。

use std::collections::HashMap;
use std::io;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// 单个 bridge 允许同时存在的转发连接数：每个连接会 spawn 线程，
/// 无上限等于把线程与 socket 耗尽交给外部调用方。
const MAX_CONNECTIONS: usize = 64;

static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

fn default_connect_timeout_ms() -> u64 {
    30_000
}

fn default_retry_ms() -> u64 {
    50
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortBridgeSpec {
    pub name: String,
    pub listen: String,
    pub target: String,
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    #[serde(default = "default_retry_ms")]
    pub retry_ms: u64,
}

impl PortBridgeSpec {
    pub fn new(
        name: impl Into<String>,
        listen: impl Into<String>,
        target: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            listen: listen.into(),
            target: target.into(),
            connect_timeout_ms: default_connect_timeout_ms(),
            retry_ms: default_retry_ms(),
        }
    }
}

pub struct PortBridge {
    name: String,
    listen: SocketAddr,
    target: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    /// 活动转发连接：stop/drop 时逐个关闭，否则已建立的 `io::copy` 会一直跑。
    active: Arc<Mutex<HashMap<u64, TcpStream>>>,
}

impl PortBridge {
    pub fn start(spec: &PortBridgeSpec) -> io::Result<Self> {
        let listen = resolve(&spec.listen)?;
        // 端口桥没有鉴权；绑到非 loopback 等于把本地 MCP 端点暴露给网络。
        if !listen.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "port bridge listen address must be loopback",
            ));
        }
        let target = resolve(&spec.target)?;
        let listener = TcpListener::bind(listen)?;
        listener.set_nonblocking(true)?;
        let listen = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let timeout = Duration::from_millis(spec.connect_timeout_ms.max(1));
        let retry = Duration::from_millis(spec.retry_ms.max(1));
        let active: Arc<Mutex<HashMap<u64, TcpStream>>> = Arc::new(Mutex::new(HashMap::new()));
        let thread_active = Arc::clone(&active);
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let id = NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed);
                        {
                            let mut table = thread_active
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            // 超过上限直接关闭，不 spawn 新线程。
                            if table.len() >= MAX_CONNECTIONS {
                                let _ = client.shutdown(Shutdown::Both);
                                continue;
                            }
                            match client.try_clone() {
                                Ok(tracked) => {
                                    table.insert(id, tracked);
                                }
                                Err(_) => {
                                    let _ = client.shutdown(Shutdown::Both);
                                    continue;
                                }
                            }
                        }
                        let stop = Arc::clone(&thread_stop);
                        let active = Arc::clone(&thread_active);
                        thread::spawn(move || {
                            forward(client, target, timeout, retry, stop, active, id)
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(50)),
                }
            }
        });
        Ok(Self {
            name: spec.name.clone(),
            listen,
            target,
            stop,
            handle: Some(handle),
            active,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen
    }

    pub fn target_addr(&self) -> SocketAddr {
        self.target
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        // accept 循环只负责停止接新连接；已建立的 `io::copy` 必须显式关闭，
        // 否则 stop/drop 之后活动转发线程会长期存活。
        let mut table = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (_, stream) in table.drain() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for PortBridge {
    fn drop(&mut self) {
        self.stop();
    }
}

fn resolve(address: &str) -> io::Result<SocketAddr> {
    address
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "address resolves to nothing"))
}

/// forward 退出（任何路径）时注销自己的登记，避免表里留下已死的写端。
struct ActiveConnection {
    active: Arc<Mutex<HashMap<u64, TcpStream>>>,
    id: u64,
}

impl Drop for ActiveConnection {
    fn drop(&mut self) {
        if let Ok(mut table) = self.active.lock() {
            table.remove(&self.id);
        }
    }
}

fn forward(
    mut client: TcpStream,
    target: SocketAddr,
    timeout: Duration,
    retry: Duration,
    stop: Arc<AtomicBool>,
    active: Arc<Mutex<HashMap<u64, TcpStream>>>,
    id: u64,
) {
    let _registered = ActiveConnection { active, id };
    let deadline = Instant::now() + timeout;
    let mut backend = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || stop.load(Ordering::Relaxed) {
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
        match TcpStream::connect_timeout(&target, remaining.min(Duration::from_millis(500))) {
            Ok(stream) => break stream,
            Err(_) => thread::sleep(retry.min(remaining)),
        }
    };
    let _ = client.set_nodelay(true);
    let _ = backend.set_nodelay(true);
    let (mut client_read, mut backend_write) = match (client.try_clone(), backend.try_clone()) {
        (Ok(client_read), Ok(backend_write)) => (client_read, backend_write),
        _ => {
            let _ = client.shutdown(Shutdown::Both);
            let _ = backend.shutdown(Shutdown::Both);
            return;
        }
    };
    let upstream = thread::spawn(move || {
        let _ = io::copy(&mut client_read, &mut backend_write);
        let _ = backend_write.shutdown(Shutdown::Write);
    });
    let _ = io::copy(&mut backend, &mut client);
    let _ = client.shutdown(Shutdown::Write);
    let _ = upstream.join();
    let _ = client.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    fn free_addr() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    }

    fn echo_once(listener: TcpListener) -> JoinHandle<()> {
        thread::spawn(move || {
            loop {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 16];
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    // 连接重试可能在监听器启动前完成握手又被丢弃；跳过空连接。
                    continue;
                }
                stream.write_all(&buffer[..read]).unwrap();
                return;
            }
        })
    }

    #[test]
    fn front_port_stays_open_while_backend_is_absent() {
        let target = free_addr();
        let bridge = PortBridge::start(&PortBridgeSpec {
            name: "gateway".into(),
            listen: "127.0.0.1:0".into(),
            target: target.to_string(),
            connect_timeout_ms: 20_000,
            retry_ms: 20,
        })
        .unwrap();
        let front = bridge.local_addr();

        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(front).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            stream.write_all(b"ping").unwrap();
            let mut buffer = [0u8; 4];
            stream.read_exact(&mut buffer).unwrap();
            buffer
        });
        thread::sleep(Duration::from_millis(150));
        let listener = TcpListener::bind(target).unwrap();
        let echo = echo_once(listener);
        assert_eq!(&client.join().unwrap(), b"ping");
        echo.join().unwrap();
        drop(bridge);
    }
}
