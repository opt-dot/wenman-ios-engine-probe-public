//! 代理适配：grammers 只支持 SOCKS5，但手机/桌面代理经常只暴露 HTTP 端口。
//!
//! 与桌面端 `src-tauri/src/http_proxy_bridge.rs` 同一思路：在本机回环地址上开一个
//! 最小 SOCKS5 服务，收到 CONNECT 后改用 HTTP CONNECT 连真正的代理。这样
//! `ConnectionParams` 只需要一个 `socks5://127.0.0.1:<port>`。
//!
//! 只支持 `http://` 上游（不伪装成 HTTPS 代理）。`socks5://` / `socks5h://`
//! 由 grammers 直接处理。

use std::{collections::HashMap, sync::OnceLock, time::Duration};

use base64::Engine as _;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Mutex,
};
use url::Url;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_RESPONSE_TIMEOUT: Duration = Duration::from_secs(12);
const TUNNEL_TIMEOUT: Duration = Duration::from_secs(30 * 60);

static BRIDGES: OnceLock<Mutex<HashMap<String, u16>>> = OnceLock::new();

fn bridges() -> &'static Mutex<HashMap<String, u16>> {
    BRIDGES.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn with_timeout<T, F>(label: &str, timeout: Duration, future: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    match tokio::time::timeout(timeout, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(format!("{label}超时（{} 秒）", timeout.as_secs())),
    }
}

#[derive(Debug, Clone)]
struct HttpProxy {
    host: String,
    port: u16,
    authorization: Option<String>,
}

fn parse_http_proxy(proxy_url: &str) -> Result<HttpProxy, String> {
    let parsed = Url::parse(proxy_url.trim()).map_err(|_| "代理地址格式无效".to_string())?;
    match parsed.scheme() {
        "http" => {}
        "https" => {
            return Err(
                "当前不支持 https:// 代理；请使用 http://、socks5:// 或 socks5h://".to_string(),
            )
        }
        scheme => return Err(format!("不支持的代理协议：{scheme}")),
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "代理地址缺少主机名".to_string())?
        .to_string();
    let port = parsed.port().unwrap_or(80);
    let authorization = if parsed.username().is_empty() {
        None
    } else {
        let credentials = format!("{}:{}", parsed.username(), parsed.password().unwrap_or(""));
        Some(base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes()))
    };
    Ok(HttpProxy {
        host,
        port,
        authorization,
    })
}

/// 确保 `proxy_url`（http://）对应的本地 SOCKS5 桥已启动，返回本地端口。
pub async fn ensure_http_proxy_bridge(proxy_url: &str) -> Result<u16, String> {
    let key = proxy_url.trim().to_string();
    if key.is_empty() {
        return Err("代理地址为空".to_string());
    }
    {
        let guard = bridges().lock().await;
        if let Some(port) = guard.get(&key) {
            return Ok(*port);
        }
    }

    let proxy = parse_http_proxy(&key)?;
    let listener = with_timeout("启动本地代理桥", CONNECT_TIMEOUT, async {
        TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|error| format!("启动本地 HTTP 代理桥失败：{error}"))
    })
    .await?;
    let local_port = listener
        .local_addr()
        .map_err(|error| format!("读取本地代理桥端口失败：{error}"))?
        .port();

    {
        let mut guard = bridges().lock().await;
        guard.insert(key, local_port);
    }

    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let proxy = proxy.clone();
                    tokio::spawn(async move {
                        let _ = handle_socks5(stream, &proxy).await;
                    });
                }
                Err(_) => break,
            }
        }
    });
    Ok(local_port)
}

async fn handle_socks5(mut client: TcpStream, proxy: &HttpProxy) -> Result<(), String> {
    let mut greeting = [0u8; 2];
    with_timeout("读取 SOCKS5 握手", HANDSHAKE_TIMEOUT, async {
        client
            .read_exact(&mut greeting)
            .await
            .map_err(|error| format!("读取 SOCKS5 握手失败：{error}"))
    })
    .await?;
    if greeting[0] != 5 {
        return Err("不是 SOCKS5 请求".to_string());
    }
    let mut methods = vec![0u8; greeting[1] as usize];
    with_timeout("读取 SOCKS5 方法", HANDSHAKE_TIMEOUT, async {
        client
            .read_exact(&mut methods)
            .await
            .map_err(|error| format!("读取 SOCKS5 方法失败：{error}"))
    })
    .await?;
    with_timeout("回复 SOCKS5 方法", HANDSHAKE_TIMEOUT, async {
        client
            .write_all(&[5, 0])
            .await
            .map_err(|error| format!("回复 SOCKS5 方法失败：{error}"))
    })
    .await?;

    let mut request = [0u8; 4];
    with_timeout("读取 SOCKS5 请求", HANDSHAKE_TIMEOUT, async {
        client
            .read_exact(&mut request)
            .await
            .map_err(|error| format!("读取 SOCKS5 请求失败：{error}"))
    })
    .await?;
    if request[1] != 1 {
        let _ = client.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await;
        return Err("SOCKS5 只支持 CONNECT".to_string());
    }

    let host = match request[3] {
        1 => {
            let mut bytes = [0u8; 4];
            with_timeout("读取 SOCKS5 IPv4", HANDSHAKE_TIMEOUT, async {
                client
                    .read_exact(&mut bytes)
                    .await
                    .map_err(|error| format!("读取 IPv4 失败：{error}"))
            })
            .await?;
            format!("{}.{}.{}.{}", bytes[0], bytes[1], bytes[2], bytes[3])
        }
        3 => {
            let mut length = [0u8; 1];
            with_timeout("读取 SOCKS5 域名长度", HANDSHAKE_TIMEOUT, async {
                client
                    .read_exact(&mut length)
                    .await
                    .map_err(|error| format!("读取域名长度失败：{error}"))
            })
            .await?;
            let mut bytes = vec![0u8; length[0] as usize];
            with_timeout("读取 SOCKS5 域名", HANDSHAKE_TIMEOUT, async {
                client
                    .read_exact(&mut bytes)
                    .await
                    .map_err(|error| format!("读取域名失败：{error}"))
            })
            .await?;
            String::from_utf8_lossy(&bytes).to_string()
        }
        4 => {
            let mut bytes = [0u8; 16];
            with_timeout("读取 SOCKS5 IPv6", HANDSHAKE_TIMEOUT, async {
                client
                    .read_exact(&mut bytes)
                    .await
                    .map_err(|error| format!("读取 IPv6 失败：{error}"))
            })
            .await?;
            format!("[{}]", std::net::Ipv6Addr::from(bytes))
        }
        _ => {
            let _ = client.write_all(&[5, 8, 0, 1, 0, 0, 0, 0, 0, 0]).await;
            return Err("不支持的 SOCKS5 地址类型".to_string());
        }
    };
    let mut port_bytes = [0u8; 2];
    with_timeout("读取 SOCKS5 目标端口", HANDSHAKE_TIMEOUT, async {
        client
            .read_exact(&mut port_bytes)
            .await
            .map_err(|error| format!("读取目标端口失败：{error}"))
    })
    .await?;
    let port = u16::from_be_bytes(port_bytes);

    let mut upstream = with_timeout("连接 HTTP 代理", CONNECT_TIMEOUT, async {
        TcpStream::connect((proxy.host.as_str(), proxy.port))
            .await
            .map_err(|error| format!("连接 HTTP 代理 {}:{} 失败：{error}", proxy.host, proxy.port))
    })
    .await?;
    let target = format!("{host}:{port}");
    let mut request =
        format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Connection: keep-alive\r\n");
    if let Some(auth) = &proxy.authorization {
        request.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    request.push_str("\r\n");
    with_timeout("发送 HTTP CONNECT", CONNECT_TIMEOUT, async {
        upstream
            .write_all(request.as_bytes())
            .await
            .map_err(|error| format!("发送 HTTP CONNECT 失败：{error}"))
    })
    .await?;

    let first_line = with_timeout("读取 HTTP CONNECT 响应", HTTP_RESPONSE_TIMEOUT, async {
        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        while response.len() < 8192 {
            let read = upstream
                .read(&mut byte)
                .await
                .map_err(|error| format!("读取 HTTP CONNECT 响应失败：{error}"))?;
            if read == 0 {
                break;
            }
            response.push(byte[0]);
            if response.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let head = String::from_utf8_lossy(&response);
        Ok(head.lines().next().unwrap_or("").to_string())
    })
    .await?;

    if !first_line.contains(" 200") {
        let _ = client.write_all(&[5, 1, 0, 1, 0, 0, 0, 0, 0, 0]).await;
        return Err(format!("HTTP 代理 CONNECT 失败：{first_line}"));
    }

    with_timeout("回复 SOCKS5 CONNECT 成功", HANDSHAKE_TIMEOUT, async {
        client
            .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
            .await
            .map_err(|error| format!("回复 SOCKS5 CONNECT 成功失败：{error}"))
    })
    .await?;
    let _ = tokio::time::timeout(
        TUNNEL_TIMEOUT,
        tokio::io::copy_bidirectional(&mut client, &mut upstream),
    )
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_proxy_with_auth() {
        let proxy = parse_http_proxy("http://user:pass@127.0.0.1:7890").unwrap();
        assert_eq!(proxy.host, "127.0.0.1");
        assert_eq!(proxy.port, 7890);
        assert_eq!(proxy.authorization.as_deref(), Some("dXNlcjpwYXNz"));
    }

    #[test]
    fn rejects_https_proxy_for_now() {
        assert!(parse_http_proxy("https://127.0.0.1:7890").is_err());
    }
}
