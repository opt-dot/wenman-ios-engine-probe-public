//! 阶段 14A-补：**代理候选 + 探测 + 自动回退**（Telegram 连接用）。
//!
//! ## 为什么需要
//!
//! 手机/桌面经常同时存在两条外网通道：
//!
//! 1. **电脑代理**（手机连电脑热点时，`http://192.168.137.1:7897`；或 `adb reverse`
//!    之后的 `http://127.0.0.1:7897`）—— 电脑上有稳定的 Clash，速度好；
//! 2. **手机自己的 VPN**（龙猫云 / Clash 的 TUN，开哪个都行）—— 电脑关机/不在同一网络时用它，
//!    对 App 来说就是"不设代理、直连"。
//!
//! 用户要的是：**电脑代理优先，连不上时自动回退到手机 VPN**，不要手动改设置。
//!
//! ## 做法
//!
//! 候选是有序列表（主代理 → 备用 1..n → 直连）。连接前**逐条探测**：
//!
//! - HTTP 代理：`CONNECT 149.154.167.51:443`，看是否回 `200 Connection established`；
//! - SOCKS5：握手 + CONNECT，看回复码是否为 0；
//! - 直连（手机 VPN）：不探测（TUN 会接管一切，探测 Telegram 反而不准），
//!   作为**最后的兜底**永远可用。
//!
//! 探测目标特意选 **Telegram 的 DC**（不是随便一个网站）：只有"这个代理真的能到
//! Telegram"才算数 —— 一个能开 80 端口但不通 Telegram 的节点（13B 真机就遇到过）
//! 会被正确判为不可用。
//!
//! 探测失败**不会**让连接失败：继续试下一条，全部失败才落到直连，并把每条的结果
//! 记进 `Selection.tried`（状态页/报告能看到"为什么回退了"）。

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// 探测目标：Telegram DC4（`149.154.167.51:443`）。
pub const PROBE_TARGET: (&str, u16) = ("149.154.167.51", 443);
/// 单条候选的探测超时。
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(2_500);

/// 代理类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyKind {
    /// 不设代理：交给系统 / 手机 VPN（TUN）
    Direct,
    /// `http://host:port`（CONNECT 隧道）
    Http,
    /// `socks5://host:port`
    Socks5,
}

impl ProxyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Http => "http",
            Self::Socks5 => "socks5",
        }
    }
}

/// 一条候选代理。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyCandidate {
    /// 原始配置串（Direct 时为空串）
    pub raw: String,
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    /// 人类可读标签（状态页显示；**不含凭据**）
    pub label: String,
}

impl ProxyCandidate {
    pub fn direct() -> Self {
        Self {
            raw: String::new(),
            kind: ProxyKind::Direct,
            host: String::new(),
            port: 0,
            label: "系统/直连（手机 VPN）".to_string(),
        }
    }

    /// 状态页/日志用的一行（不含密码）。
    pub fn display(&self) -> String {
        match self.kind {
            ProxyKind::Direct => self.label.clone(),
            _ => format!("{}（{}://{}:{}）", self.label, self.kind.as_str(), self.host, self.port),
        }
    }
}

/// 解析一条配置串。
///
/// 认：空 / `direct` / `none` / `system` / `off` → 直连；
/// `http://h:p` / `https://h:p` → HTTP；`socks5://h:p` / `socks5h://h:p` → SOCKS5。
pub fn parse_candidate(raw: &str) -> Result<ProxyCandidate, String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.is_empty()
        || matches!(lower.as_str(), "direct" | "none" | "system" | "off" | "直连" | "系统")
    {
        return Ok(ProxyCandidate::direct());
    }
    let (kind, rest) = if let Some(rest) = lower
        .strip_prefix("http://")
        .map(|_| &trimmed[7..])
        .or_else(|| {
            lower
                .strip_prefix("https://")
                .map(|_| &trimmed[8..])
        })
    {
        (ProxyKind::Http, rest)
    } else if let Some(rest) = lower
        .strip_prefix("socks5h://")
        .map(|_| &trimmed[10..])
        .or_else(|| lower.strip_prefix("socks5://").map(|_| &trimmed[9..]))
    {
        (ProxyKind::Socks5, rest)
    } else {
        return Err(format!(
            "代理要写 scheme：http://host:port 或 socks5://host:port（收到 {trimmed:?}）"
        ));
    };
    // 去掉可能的 user:pass@ 与路径
    let authority = rest.split('/').next().unwrap_or(rest);
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = split_host_port(host_port)
        .ok_or_else(|| format!("代理地址缺端口：{trimmed:?}（要写成 host:port）"))?;
    if host.is_empty() {
        return Err(format!("代理地址缺主机：{trimmed:?}"));
    }
    let label = if kind == ProxyKind::Http && (host == "127.0.0.1" || host == "localhost") {
        "本机代理（adb reverse / 手机本地）".to_string()
    } else {
        "代理".to_string()
    };
    Ok(ProxyCandidate {
        raw: trimmed.to_string(),
        kind,
        host,
        port,
        label,
    })
}

fn split_host_port(value: &str) -> Option<(String, u16)> {
    // 支持 [::1]:8080
    if let Some(rest) = value.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = tail.strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((host.to_string(), port));
    }
    let (host, port) = value.rsplit_once(':')?;
    Some((host.to_string(), port.parse::<u16>().ok()?))
}

/// 解析「主代理 + 备用列表」，返回（候选，坏条目的错误）。
///
/// 顺序：主代理 → 备用 1..n → 直连（永远追加在最后，作为兜底）。
pub fn parse_candidates(
    primary: Option<&str>,
    fallbacks: &[String],
) -> (Vec<ProxyCandidate>, Vec<String>) {
    let mut out = Vec::new();
    let mut errors = Vec::new();
    let mut push = |raw: &str, out: &mut Vec<ProxyCandidate>, errors: &mut Vec<String>| {
        match parse_candidate(raw) {
            Ok(candidate) => {
                if !out.iter().any(|existing| existing.raw == candidate.raw) {
                    out.push(candidate);
                }
            }
            Err(error) => errors.push(error),
        }
    };
    if let Some(primary) = primary {
        push(primary, &mut out, &mut errors);
    }
    for fallback in fallbacks {
        push(fallback, &mut out, &mut errors);
    }
    if !out.iter().any(|candidate| candidate.kind == ProxyKind::Direct) {
        out.push(ProxyCandidate::direct());
    }
    (out, errors)
}

/// 一次探测的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeOutcome {
    pub ok: bool,
    pub ms: u64,
    /// 失败原因（人话；不含任何凭据）
    pub error: Option<String>,
}

impl ProbeOutcome {
    fn ok(ms: u64) -> Self {
        Self { ok: true, ms, error: None }
    }

    fn fail(ms: u64, error: impl Into<String>) -> Self {
        Self {
            ok: false,
            ms,
            error: Some(error.into()),
        }
    }
}

fn resolve(host: &str, port: u16) -> Result<SocketAddr, String> {
    let mut addrs = (host, port)
        .to_socket_addrs()
        .map_err(|error| format!("解析 {host}:{port} 失败：{error}"))?;
    addrs
        .next()
        .ok_or_else(|| format!("{host}:{port} 没有可用地址"))
}

/// 探测一条候选（`Direct` 直接算可用）。
pub fn probe(candidate: &ProxyCandidate, timeout: Duration) -> ProbeOutcome {
    let started = Instant::now();
    if candidate.kind == ProxyKind::Direct {
        return ProbeOutcome::ok(0);
    }
    let addr = match resolve(&candidate.host, candidate.port) {
        Ok(addr) => addr,
        Err(error) => return ProbeOutcome::fail(elapsed_ms(started), error),
    };
    let mut stream = match TcpStream::connect_timeout(&addr, timeout) {
        Ok(stream) => stream,
        Err(error) => {
            return ProbeOutcome::fail(
                elapsed_ms(started),
                format!("连不上 {}:{}（{error}）", candidate.host, candidate.port),
            )
        }
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let result = match candidate.kind {
        ProxyKind::Http => probe_http(&mut stream),
        ProxyKind::Socks5 => probe_socks5(&mut stream),
        ProxyKind::Direct => Ok(()),
    };
    match result {
        Ok(()) => ProbeOutcome::ok(elapsed_ms(started)),
        Err(error) => ProbeOutcome::fail(elapsed_ms(started), error),
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u64::MAX as u128) as u64
}

fn probe_http(stream: &mut TcpStream) -> Result<(), String> {
    let (host, port) = PROBE_TARGET;
    let request = format!(
        "CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\nProxy-Connection: Keep-Alive\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("写 CONNECT 失败：{error}"))?;
    let mut buffer = [0u8; 256];
    let read = stream
        .read(&mut buffer)
        .map_err(|error| format!("等 CONNECT 响应失败：{error}"))?;
    if read == 0 {
        return Err("代理没有回 CONNECT 响应（连接被关）".to_string());
    }
    let text = String::from_utf8_lossy(&buffer[..read]);
    let first = text.lines().next().unwrap_or("");
    if first.contains(" 200") {
        Ok(())
    } else {
        Err(format!("代理拒绝 CONNECT：{first}"))
    }
}

fn probe_socks5(stream: &mut TcpStream) -> Result<(), String> {
    stream
        .write_all(&[0x05, 0x01, 0x00])
        .map_err(|error| format!("写 SOCKS5 握手失败：{error}"))?;
    let mut greeting = [0u8; 2];
    stream
        .read_exact(&mut greeting)
        .map_err(|error| format!("SOCKS5 握手无响应：{error}"))?;
    if greeting != [0x05, 0x00] {
        return Err(format!(
            "SOCKS5 不认免认证（{:02x}{:02x}）",
            greeting[0], greeting[1]
        ));
    }
    let (host, port) = PROBE_TARGET;
    let ip: Ipv4Addr = host
        .parse()
        .map_err(|_| format!("探测目标不是 IPv4：{host}"))?;
    let mut request = vec![0x05, 0x01, 0x00, 0x01];
    request.extend_from_slice(&ip.octets());
    request.extend_from_slice(&port.to_be_bytes());
    stream
        .write_all(&request)
        .map_err(|error| format!("写 SOCKS5 CONNECT 失败：{error}"))?;
    let mut reply = [0u8; 10];
    stream
        .read_exact(&mut reply)
        .map_err(|error| format!("SOCKS5 CONNECT 无响应：{error}"))?;
    if reply[0] != 0x05 {
        return Err("SOCKS5 回复版本不对".to_string());
    }
    if reply[1] != 0x00 {
        return Err(format!("SOCKS5 CONNECT 失败（code={}）", reply[1]));
    }
    Ok(())
}

/// 选择结果（状态页直接序列化）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    pub active: ProxyCandidate,
    pub probe: ProbeOutcome,
    /// 按顺序试过的候选（含最后选中的那条）
    pub tried: Vec<(String, ProbeOutcome)>,
    pub note: String,
}

/// 依次探测，选第一条可用的；全失败则回退到直连。
pub fn select(candidates: &[ProxyCandidate], timeout: Duration) -> Selection {
    let mut tried: Vec<(String, ProbeOutcome)> = Vec::new();
    for candidate in candidates {
        let outcome = probe(candidate, timeout);
        tried.push((candidate.display(), outcome.clone()));
        if outcome.ok {
            let note = if tried.len() == 1 {
                format!("使用{}（探测 {}ms）", candidate.display(), outcome.ms)
            } else {
                format!(
                    "前面的代理不可用，已回退到{}（探测 {}ms）",
                    candidate.display(),
                    outcome.ms
                )
            };
            return Selection {
                active: candidate.clone(),
                probe: outcome,
                tried,
                note,
            };
        }
    }
    // 理论上 parse_candidates 永远追加了 Direct，这里仍兜底。
    let direct = ProxyCandidate::direct();
    Selection {
        active: direct.clone(),
        probe: ProbeOutcome::ok(0),
        tried,
        note: "所有代理都不可用，回退到系统/直连（手机 VPN）".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    fn short() -> Duration {
        Duration::from_millis(700)
    }

    #[test]
    fn parses_direct_http_and_socks5() {
        assert_eq!(parse_candidate("").expect("空").kind, ProxyKind::Direct);
        assert_eq!(parse_candidate("direct").expect("direct").kind, ProxyKind::Direct);
        assert_eq!(parse_candidate(" system ").expect("system").kind, ProxyKind::Direct);
        let http = parse_candidate("http://192.168.137.1:7897").expect("http");
        assert_eq!(http.kind, ProxyKind::Http);
        assert_eq!(http.host, "192.168.137.1");
        assert_eq!(http.port, 7897);
        let socks = parse_candidate("socks5h://127.0.0.1:7891").expect("socks");
        assert_eq!(socks.kind, ProxyKind::Socks5);
        assert_eq!(socks.port, 7891);
        // 带 user:pass@ 的也能解析，但 label 里不出现凭据
        let auth = parse_candidate("http://user:pass@10.0.0.2:8080").expect("auth");
        assert_eq!(auth.host, "10.0.0.2");
        assert!(!auth.display().contains("pass"), "{}", auth.display());
        // 缺 scheme / 缺端口 要报错，不猜
        assert!(parse_candidate("192.168.137.1:7897").is_err());
        assert!(parse_candidate("http://192.168.137.1").is_err());
    }

    #[test]
    fn candidate_order_is_primary_then_fallbacks_then_direct() {
        let (candidates, errors) = parse_candidates(
            Some("http://192.168.137.1:7897"),
            &["http://127.0.0.1:7897".to_string(), "direct".to_string()],
        );
        assert!(errors.is_empty(), "{errors:?}");
        let kinds: Vec<&str> = candidates.iter().map(|c| c.kind.as_str()).collect();
        assert_eq!(kinds, vec!["http", "http", "direct"]);
        assert_eq!(candidates[0].port, 7897);
        assert_eq!(candidates[1].port, 7897);
        // 重复的主代理不会重复探测
        let (deduped, _) = parse_candidates(
            Some("http://a:1"),
            &["http://a:1".to_string(), "http://b:2".to_string()],
        );
        assert_eq!(deduped.len(), 3, "a / b / direct");
        // 坏条目进 errors，不影响其它候选
        let (candidates, errors) = parse_candidates(Some("http://a"), &["http://b:2".to_string()]);
        assert_eq!(errors.len(), 1);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates.last().map(|c| c.kind), Some(ProxyKind::Direct));
    }

    /// 假 HTTP 代理：读 CONNECT 后回 `status`。
    fn fake_http_proxy(status: &'static str) -> (u16, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
        let port = listener.local_addr().expect("地址").port();
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 512];
                let _ = stream.read(&mut buffer);
                let _ = stream.write_all(status.as_bytes());
                let _ = stream.flush();
            }
        });
        (port, handle)
    }

    #[test]
    fn http_proxy_probe_accepts_200_and_rejects_403() {
        let (port, handle) = fake_http_proxy("HTTP/1.1 200 Connection established\r\n\r\n");
        let candidate = parse_candidate(&format!("http://127.0.0.1:{port}")).expect("解析");
        let outcome = probe(&candidate, short());
        assert!(outcome.ok, "{outcome:?}");
        handle.join().expect("线程");

        let (port, handle) = fake_http_proxy("HTTP/1.1 403 Forbidden\r\n\r\n");
        let candidate = parse_candidate(&format!("http://127.0.0.1:{port}")).expect("解析");
        let outcome = probe(&candidate, short());
        assert!(!outcome.ok);
        assert!(outcome.error.unwrap_or_default().contains("403"));
        handle.join().expect("线程");
    }

    #[test]
    fn dead_proxy_fails_fast_and_direct_is_always_ok() {
        // 先占一个端口再关掉：几乎必然拒绝连接
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
        let port = listener.local_addr().expect("地址").port();
        drop(listener);
        let candidate = parse_candidate(&format!("http://127.0.0.1:{port}")).expect("解析");
        let outcome = probe(&candidate, short());
        assert!(!outcome.ok);
        assert!(outcome.ms < 2_000, "失败要快速返回：{outcome:?}");

        let direct = ProxyCandidate::direct();
        assert!(probe(&direct, short()).ok, "直连永远算可用（兜底）");
    }

    #[test]
    fn socks5_probe_does_the_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
        let port = listener.local_addr().expect("地址").port();
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut greeting = [0u8; 3];
                let _ = stream.read_exact(&mut greeting);
                let _ = stream.write_all(&[0x05, 0x00]);
                let mut connect = [0u8; 10];
                let _ = stream.read_exact(&mut connect);
                let _ = stream.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0]);
            }
        });
        let candidate = parse_candidate(&format!("socks5://127.0.0.1:{port}")).expect("解析");
        let outcome = probe(&candidate, short());
        assert!(outcome.ok, "{outcome:?}");
        handle.join().expect("线程");
    }

    #[test]
    fn selection_falls_back_in_order_and_reports_why() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
        let dead_port = listener.local_addr().expect("地址").port();
        drop(listener);
        let (good_port, handle) = fake_http_proxy("HTTP/1.1 200 Connection established\r\n\r\n");
        let (candidates, _) = parse_candidates(
            Some(&format!("http://127.0.0.1:{dead_port}")),
            &[format!("http://127.0.0.1:{good_port}")],
        );
        let selection = select(&candidates, short());
        assert_eq!(selection.active.kind, ProxyKind::Http);
        assert_eq!(selection.active.port, good_port);
        assert_eq!(selection.tried.len(), 2);
        assert!(!selection.tried[0].1.ok);
        assert!(selection.tried[1].1.ok);
        assert!(selection.note.contains("回退"), "{}", selection.note);
        handle.join().expect("线程");
    }

    #[test]
    fn when_every_proxy_fails_we_land_on_direct() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
        let dead_port = listener.local_addr().expect("地址").port();
        drop(listener);
        let (candidates, _) = parse_candidates(
            Some(&format!("http://127.0.0.1:{dead_port}")),
            &[],
        );
        let selection = select(&candidates, short());
        assert_eq!(selection.active.kind, ProxyKind::Direct);
        assert!(
            selection.note.contains("回退到系统/直连"),
            "{}",
            selection.note
        );
        // 候选表里没有 Direct 时，兜底分支也要落到直连
        let only_proxy = vec![parse_candidate(&format!("http://127.0.0.1:{dead_port}")).expect("解析")];
        let selection = select(&only_proxy, short());
        assert_eq!(selection.active.kind, ProxyKind::Direct);
        assert!(
            selection.note.contains("所有代理都不可用"),
            "{}",
            selection.note
        );
    }
}
