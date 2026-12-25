//! AI 写作接入：探活 + 拉模型列表（以及后面要用的对话请求）。
//!
//! 走 OpenAI 兼容协议（DeepSeek 官方 API 就是这一套），所以：
//!   - 地址由用户填（默认 `https://api.deepseek.com`），换别的兼容服务也能用；
//!   - 拉模型列表 = `GET {base}/models`；
//!   - 以后的对话 = `POST {base}/chat/completions`。
//!
//! 为什么放在 core 而不是 Tauri 层：HTTP 客户端（ureq）和代理处理都在 core 这边，
//! Tauri 那边只要 `spawn_blocking` 包一层就能用，也方便写单测。

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 用户没填地址时的默认值（DeepSeek 官方）。
pub const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";

/// 探活结果：实际可用的 base + 模型列表 + 耗时。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiProbe {
    /// 实际请求成功的 base（可能被补上了 `/v1`），前端把它存下来最省事
    pub base_url: String,
    pub models: Vec<String>,
    pub elapsed_ms: u64,
}

/// 把用户填的地址归一化成 base。
///
/// 用户可能填的是：`https://api.deepseek.com`、`https://api.deepseek.com/`、
/// `.../v1`、甚至整条 `.../v1/chat/completions`（从文档里直接复制的）。
/// 这里统一去掉尾部斜杠和常见的端点后缀。
pub fn normalize_base(input: &str) -> String {
    let mut text = input.trim().trim_end_matches('/').to_string();
    for suffix in ["/chat/completions", "/completions", "/models"] {
        if let Some(stripped) = text.strip_suffix(suffix) {
            text = stripped.trim_end_matches('/').to_string();
            break;
        }
    }
    if text.is_empty() {
        DEFAULT_BASE_URL.to_string()
    } else {
        text
    }
}

/// 探测顺序：先按用户给的 base 直接试，再试补 `/v1` 的版本。
/// DeepSeek 两种都通；别的兼容服务常常只认其中一种。
fn candidates(base: &str) -> Vec<String> {
    let mut list = vec![format!("{base}/models")];
    if !base.ends_with("/v1") {
        list.push(format!("{base}/v1/models"));
    }
    list
}

fn agent(proxy: Option<&str>, timeout: Duration) -> Result<ureq::Agent> {
    Ok(builder(proxy)?.timeout(timeout).build())
}

/// AgentBuilder 的公共部分（UA + 代理）。两种超时策略共用它。
fn builder(proxy: Option<&str>) -> Result<ureq::AgentBuilder> {
    let mut builder =
        ureq::AgentBuilder::new().user_agent("Wenman/0.1 (novel writing; local desktop/mobile app)");
    if let Some(proxy) = proxy.filter(|value| !value.trim().is_empty()) {
        if let Ok(proxy) = ureq::Proxy::new(proxy) {
            builder = builder.proxy(proxy);
        }
    }
    Ok(builder)
}

// ===================== 长任务（流式写作 / 整理卡片）的超时策略 =====================
//
// 2026-09-14 真机踩坑：原来这里是"整条请求 120 秒总超时"。写一章常常要两三分钟，
// 手机一锁屏 / 一切后台，Android 会把 app 冻一会儿，那份**墙上时钟**照样在走 ——
// 回到前台时早过期了，界面就报"任务失败"。
//
// 用户的要求是："只要没关机就得接着干"。所以流式写作改成：
//   · 不设整条请求的总时长（跑多久都行，只要还在收数据）；
//   · 连接 / 单次读 / 单次写各有上限（连不上、真断了要能及时报出来）；
//   · 真正判定"断了"的是[多久一个字节都没收到]，见 `STREAM_IDLE_LIMIT`。
// 单次读设成 60 秒只是为了让"停止写作"能在 1 分钟内打断阻塞的 read，不是失败门槛。

/// 建立 TCP/TLS 连接的上限。
const STREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// 单次 socket 写上限。
const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// 单次 socket 读上限（收到任意一个字节就算一次读）。
const STREAM_READ_SLICE: Duration = Duration::from_secs(60);
/// 多久收不到**任何**字节才算断线。思维链、正文、心跳行都算"活着"。
pub const STREAM_IDLE_LIMIT: Duration = Duration::from_secs(300);
/// 非流式请求（整理卡片）的空闲上限：整包 JSON 一次性回来，中间不会有心跳，
/// 所以这个必须明显大于"模型思考到出结果"的时间。
const COMPLETE_IDLE_LIMIT: Duration = Duration::from_secs(180);

/// 给上传图片用（`images.rs` 调）：同样是"只给单次读写设上限、不设总时长"。
pub fn stream_agent_for_upload(proxy: Option<&str>) -> Result<ureq::Agent> {
    stream_agent(proxy)
}

/// 长任务用的客户端：只给连接/单次读写设上限，**不设整条请求的总时长**。
fn stream_agent(proxy: Option<&str>) -> Result<ureq::Agent> {
    Ok(builder(proxy)?
        .timeout_connect(STREAM_CONNECT_TIMEOUT)
        .timeout_write(STREAM_WRITE_TIMEOUT)
        .timeout_read(STREAM_READ_SLICE)
        .build())
}

fn is_transient_read_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::Interrupted
    )
}

/// 给阻塞读加一层"空闲判定"。
///
/// 底层 socket 的读超时（[`STREAM_READ_SLICE`]）到了不算失败 —— 只要
/// [`STREAM_IDLE_LIMIT`] 之内收到过数据就继续等下去。被系统冻结、Wi-Fi 打盹、
/// 服务端出字慢，都靠这一层熬过去；真正的断线（一个字节都不来）才报错。
struct IdleReader<'a, R> {
    inner: R,
    cancelled: &'a std::sync::atomic::AtomicBool,
    last_data: Instant,
    idle_limit: Duration,
}

impl<'a, R: std::io::Read> IdleReader<'a, R> {
    fn new(inner: R, cancelled: &'a std::sync::atomic::AtomicBool, idle_limit: Duration) -> Self {
        Self {
            inner,
            cancelled,
            last_data: Instant::now(),
            idle_limit,
        }
    }
}

impl<R: std::io::Read> std::io::Read for IdleReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::sync::atomic::Ordering;

        loop {
            if self.cancelled.load(Ordering::Relaxed) {
                // 取消 = 直接当 EOF 收尾。
                // 注意**不能**返回 Interrupted：std 的 read_to_string / lines 会把
                // Interrupted 当成"重试"，于是这里会变成死循环（实测跑挂过测试）。
                return Ok(0);
            }
            let started = Instant::now();
            match self.inner.read(buf) {
                Ok(read) => {
                    if read > 0 {
                        self.last_data = Instant::now();
                    }
                    return Ok(read);
                }
                Err(error) if is_transient_read_error(&error) => {
                    let idle = self.last_data.elapsed();
                    if idle >= self.idle_limit {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!("{} 秒没收到任何数据，连接像是断了", idle.as_secs().max(1)),
                        ));
                    }
                    // 万一底层是"非阻塞"的（立刻返回），别在这儿空转烧 CPU
                    if started.elapsed() < Duration::from_millis(5) {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// 把 HTTP 错误翻成人能看懂的话。
fn describe_http_error(code: u16, body: &str) -> String {
    let snippet: String = body.chars().take(180).collect();
    let hint = match code {
        401 => "（API Key 不对，或者复制时少了字符）",
        402 => "（余额不足）",
        403 => "（没有权限，检查 Key 或账号状态）",
        404 => "（地址不对，检查是不是少了 /v1）",
        429 => "（请求太频繁，歇一下再试）",
        _ => "",
    };
    if snippet.trim().is_empty() {
        format!("HTTP {code} {hint}")
    } else {
        format!("HTTP {code} {hint}：{snippet}")
    }
}

fn call_models(agent: &ureq::Agent, url: &str, api_key: &str) -> Result<Vec<String>> {
    let response = agent
        .get(url)
        .set("Authorization", &format!("Bearer {api_key}"))
        .call()
        .map_err(|error| match error {
            ureq::Error::Status(code, response) => {
                let body = response.into_string().unwrap_or_default();
                anyhow!(describe_http_error(code, &body))
            }
            other => anyhow!("连不上：{other}"),
        })?;

    let value: Value = response.into_json().context("响应不是 JSON")?;
    // OpenAI 兼容格式：{ "data": [ { "id": "deepseek-chat", ... }, ... ] }
    let models: Vec<String> = value
        .get("data")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str))
                .map(|id| id.to_string())
                .collect()
        })
        .unwrap_or_default();

    if models.is_empty() {
        bail!("连上了，但响应里没有模型列表（这个服务可能不是 OpenAI 兼容接口）");
    }
    Ok(models)
}

/// 探活 + 拉模型列表。`proxy` 传 `None` 就是直连（DeepSeek 国内可直连）。
pub fn probe(base_url: &str, api_key: &str, proxy: Option<&str>) -> Result<AiProbe> {
    let base = normalize_base(base_url);
    let key = api_key.trim();
    if key.is_empty() {
        bail!("先填 API Key");
    }

    let agent = agent(proxy, Duration::from_secs(20))?;
    let started = Instant::now();
    let mut failures: Vec<String> = Vec::new();

    for url in candidates(&base) {
        match call_models(&agent, &url, key) {
            Ok(models) => {
                let resolved = url.trim_end_matches("/models").to_string();
                return Ok(AiProbe {
                    base_url: resolved,
                    models,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                });
            }
            Err(error) => {
                let text = error.to_string();
                // 认证/额度类错误说明"地址是对的，是这个账号不行"，不用再试另一个候选地址
                if ["HTTP 401", "HTTP 402", "HTTP 403", "HTTP 429"]
                    .iter()
                    .any(|code| text.contains(code))
                {
                    return Err(error);
                }
                failures.push(text);
            }
        }
    }

    Err(anyhow!(
        "连接失败：{}",
        if failures.is_empty() {
            "没有可用的地址".to_string()
        } else {
            failures.join("；")
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_base_urls() {
        assert_eq!(normalize_base("https://api.deepseek.com/"), "https://api.deepseek.com");
        assert_eq!(normalize_base("  https://api.deepseek.com/v1  "), "https://api.deepseek.com/v1");
        assert_eq!(
            normalize_base("https://api.deepseek.com/v1/chat/completions"),
            "https://api.deepseek.com/v1"
        );
        assert_eq!(normalize_base("https://api.deepseek.com/models"), "https://api.deepseek.com");
        assert_eq!(normalize_base(""), DEFAULT_BASE_URL);
    }

    #[test]
    fn candidate_order_avoids_duplicate_v1() {
        assert_eq!(
            candidates("https://api.deepseek.com"),
            vec![
                "https://api.deepseek.com/models",
                "https://api.deepseek.com/v1/models"
            ]
        );
        assert_eq!(
            candidates("https://api.deepseek.com/v1"),
            vec!["https://api.deepseek.com/v1/models"]
        );
    }

    #[test]
    fn empty_key_is_rejected_before_any_request() {
        let error = probe("https://api.deepseek.com", "   ", None).unwrap_err();
        assert!(error.to_string().contains("API Key"));
    }

    // ===================== 空闲读（"切后台也能接着写"的那一层） =====================

    /// 假装是 socket：先按剧本"沉默"几次（返回 WouldBlock，等价于读超时），再吐数据。
    struct FakeReader {
        steps: Vec<Step>,
        taken: usize,
    }

    #[derive(Clone)]
    enum Step {
        /// 沉默这么久，然后返回 WouldBlock（= 底层 socket 读超时）
        Silence(Duration),
        /// 吐出这段字节
        Data(&'static str),
        /// 真正的错误（比如连接被重置）
        Fail,
        /// EOF
        Eof,
    }

    impl FakeReader {
        fn new(steps: Vec<Step>) -> Self {
            Self { steps, taken: 0 }
        }
    }

    impl std::io::Read for FakeReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let step = self.steps.get(self.taken);
            self.taken += 1;
            match step {
                Some(Step::Silence(duration)) => {
                    std::thread::sleep(*duration);
                    Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "timeout"))
                }
                Some(Step::Data(text)) => {
                    let bytes = text.as_bytes();
                    let take = bytes.len().min(buf.len());
                    buf[..take].copy_from_slice(&bytes[..take]);
                    Ok(take)
                }
                Some(Step::Fail) => Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "reset",
                )),
                Some(Step::Eof) | None => Ok(0),
            }
        }
    }

    /// 只要空闲时长没到门槛，读超时就只是"继续等"，不是失败。
    #[test]
    fn idle_reader_tolerates_read_timeouts_while_data_keeps_coming() {
        use std::io::Read;

        let never = std::sync::atomic::AtomicBool::new(false);
        let fake = FakeReader::new(vec![
            Step::Silence(Duration::from_millis(30)),
            Step::Silence(Duration::from_millis(30)),
            Step::Silence(Duration::from_millis(30)),
            Step::Data("第一段"),
            Step::Silence(Duration::from_millis(30)),
            Step::Data("第二段"),
            Step::Eof,
        ]);
        // 门槛 150ms：单次沉默 30ms，中间还夹着数据，永远不该失败
        let mut reader = IdleReader::new(fake, &never, Duration::from_millis(150));
        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        assert_eq!(text, "第一段第二段");
    }

    /// 一个字节都不来、超过门槛 → 报"断了"，而不是无限等下去。
    #[test]
    fn idle_reader_fails_after_idle_limit_without_any_data() {
        use std::io::Read;

        let never = std::sync::atomic::AtomicBool::new(false);
        let fake = FakeReader::new(vec![Step::Silence(Duration::from_millis(40)); 10]);
        let mut reader = IdleReader::new(fake, &never, Duration::from_millis(60));
        let error = reader.read_to_string(&mut String::new()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("没收到任何数据"), "{error}");
    }

    /// 真正的网络错误要立刻透传，不要被"空闲判定"吞掉。
    #[test]
    fn idle_reader_passes_real_errors_through() {
        use std::io::Read;

        let never = std::sync::atomic::AtomicBool::new(false);
        let fake = FakeReader::new(vec![Step::Fail]);
        let mut reader = IdleReader::new(fake, &never, Duration::from_secs(60));
        let error = reader.read_to_string(&mut String::new()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
    }

    /// 取消标志要在阻塞读里也能生效（否则"停止"得等一整片读超时）。
    /// 取消的表现是"立刻 EOF"——不用等底层读超时，也不会被当成错误报出来。
    #[test]
    fn idle_reader_stops_on_cancel() {
        use std::io::Read;

        let cancelled = std::sync::atomic::AtomicBool::new(true);
        // 剧本全是"沉默 40ms"，但取消标志一开始就是 true，所以一步都不该走
        let fake = FakeReader::new(vec![Step::Silence(Duration::from_millis(40)); 10]);
        let mut reader = IdleReader::new(fake, &cancelled, Duration::from_secs(60));
        let started = std::time::Instant::now();
        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        assert_eq!(text, "");
        assert!(started.elapsed() < Duration::from_millis(20), "取消没有立刻生效");
    }
}

// ===================== 流式写作 =====================

/// 流式回调：`kind` 是 `"thinking"`（思维链）或 `"content"`（正文）。
pub struct ChatRequest<'a> {
    pub base_url: &'a str,
    pub api_key: &'a str,
    pub model: &'a str,
    /// 已经拼好的完整 prompt（前端拼，这里只负责发）
    pub prompt: &'a str,
    pub proxy: Option<&'a str>,
    /// 取消标志：读流循环每一块都检查，置位就尽快退出
    pub cancelled: &'a std::sync::atomic::AtomicBool,
    /// 温度（DeepSeek 默认 1.0；写作场景偏一点点更稳）
    pub temperature: f32,
    /// 参考图的 file_id（DeepSeek Files API 上传后拿到的 `file-api-…`）。
    /// 空数组 = 纯文本请求（老行为不变）；非空就把 content 组建成"文本 + 图片"数组。
    pub images: &'a [String],
}

/// 把 messages 里 user 的 content 按有没有图组装好。
///
/// 图片只能出现在 user 消息里（放 system/assistant 会 400），我们本来就只发一条 user，
/// 所以这里只处理这一种情况。
fn user_content(prompt: &str, images: &[String]) -> Value {
    if images.is_empty() {
        return Value::String(prompt.to_string());
    }
    let mut parts = vec![serde_json::json!({ "type": "text", "text": prompt })];
    for file_id in images {
        parts.push(serde_json::json!({ "type": "file", "file_id": file_id }));
    }
    Value::Array(parts)
}

/// 一次流式写作收到的全文（前端漏收事件时用它兜底 —— 比如切后台时事件排队）。
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct ChatOutcome {
    /// 思维链（`reasoning_content`）全文
    pub thinking: String,
    /// 正文（`content`）全文
    pub content: String,
    /// 服务端给的结束原因（`choices[0].finish_reason`）：`stop` / `length` 等。
    pub finish_reason: Option<String>,
    /// 是否真的收到了 `data: [DONE]`。没有就说明流被提前关掉/截断了。
    pub saw_done: bool,
    /// 是否因用户取消而提前收尾（取消不是成功写完）。
    pub cancelled: bool,
}

impl ChatOutcome {
    pub fn chars(&self) -> usize {
        self.content.chars().count()
    }
}

/// 处理一条 SSE `data:` 负载。返回 true 表示遇到 `[DONE]`、调用方应结束读流。
///
/// P06-3 / NOVEL-12：同时记录 `finish_reason` 与 `[DONE]` —— 只看 delta 无法区分
/// “正常写完”和“服务端没发 [DONE] 就关流/模型被 max_tokens 截断”。
fn apply_stream_payload(
    data: &str,
    outcome: &mut ChatOutcome,
    on_delta: &mut impl FnMut(&str, &str),
) -> bool {
    if data == "[DONE]" {
        outcome.saw_done = true;
        return true;
    }
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return false; // 半个 JSON / 心跳之类，跳过就好
    };
    let Some(choice) = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|list| list.first())
    else {
        return false;
    };
    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
        if !reason.is_empty() {
            outcome.finish_reason = Some(reason.to_string());
        }
    }
    let Some(delta) = choice.get("delta") else {
        return false;
    };
    if let Some(thinking) = delta.get("reasoning_content").and_then(Value::as_str) {
        if !thinking.is_empty() {
            outcome.thinking.push_str(thinking);
            on_delta("thinking", thinking);
        }
    }
    if let Some(content) = delta.get("content").and_then(Value::as_str) {
        if !content.is_empty() {
            outcome.content.push_str(content);
            on_delta("content", content);
        }
    }
    false
}

/// 发一次流式对话请求，边收边回调，返回全文。
///
/// DeepSeek 的思维链走 `delta.reasoning_content`，正文走 `delta.content` ——
/// 正好对上前端那四段动画（等待 → 思维链 → 折叠 → 正文）。
///
/// 超时策略见文件上半部分：**没有整条请求的总时长**，只要还在收数据就能一直写下去。
pub fn chat_stream(
    request: ChatRequest<'_>,
    mut on_delta: impl FnMut(&str, &str),
) -> Result<ChatOutcome> {
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::Ordering;

    let base = normalize_base(request.base_url);
    let chat_url = format!("{base}/chat/completions");
    let agent = stream_agent(request.proxy)?;

    let body = serde_json::json!({
        "model": request.model,
        "messages": [{ "role": "user", "content": user_content(request.prompt, request.images) }],
        "stream": true,
        "temperature": request.temperature,
    });

    let response = agent
        .post(&chat_url)
        .set("Authorization", &format!("Bearer {}", request.api_key))
        .set("Accept", "text/event-stream")
        .send_json(body)
        .map_err(|error| match error {
            ureq::Error::Status(code, response) => {
                let body = response.into_string().unwrap_or_default();
                anyhow!(describe_http_error(code, &body))
            }
            other => anyhow!("连不上：{other}"),
        })?;

    let mut outcome = ChatOutcome::default();
    let reader = BufReader::new(IdleReader::new(
        response.into_reader(),
        request.cancelled,
        STREAM_IDLE_LIMIT,
    ));
    for line in reader.lines() {
        if request.cancelled.load(Ordering::Relaxed) {
            outcome.cancelled = true;
            break;
        }
        let line = line.context("读取流式响应失败")?;
        let line = line.trim();
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if apply_stream_payload(data, &mut outcome, &mut on_delta) {
            break;
        }
    }
    if request.cancelled.load(Ordering::Relaxed) {
        outcome.cancelled = true;
    }

    Ok(outcome)
}

/// 非流式对话：给"整理卡片"这类一次性任务用（拿完整结果，不用流）。
///
/// `json_mode` 开 OpenAI 兼容的 JSON mode（`response_format`）—— 整理卡片必须开：
/// 模型偶尔会在 JSON 字符串里写裸换行，前端直接 parse 就崩（实测踩到
/// "整理结果不是合法 JSON"），开了之后由服务端保证是合法 JSON。
///
/// 超时：同样不设整条请求的总时长（整理卡片也可能被切后台），只判"多久没收到字节"。
pub fn complete(
    base_url: &str,
    api_key: &str,
    model: &str,
    prompt: &str,
    proxy: Option<&str>,
    temperature: f32,
    json_mode: bool,
) -> Result<String> {
    complete_with_images(base_url, api_key, model, prompt, proxy, temperature, json_mode, &[])
}

/// 带参考图的非流式补全（"看图写设定"用：把图片交给模型，让它产出可编辑的描述）。
pub fn complete_with_images(
    base_url: &str,
    api_key: &str,
    model: &str,
    prompt: &str,
    proxy: Option<&str>,
    temperature: f32,
    json_mode: bool,
    images: &[String],
) -> Result<String> {
    use std::io::{BufReader, Read};

    let base = normalize_base(base_url);
    let agent = stream_agent(proxy)?;
    let mut body = serde_json::json!({
        "model": model,
        "messages": [{ "role": "user", "content": user_content(prompt, images) }],
        "stream": false,
        "temperature": temperature,
    });
    if json_mode {
        body["response_format"] = serde_json::json!({ "type": "json_object" });
    }

    let response = agent
        .post(&format!("{base}/chat/completions"))
        .set("Authorization", &format!("Bearer {api_key}"))
        .send_json(body)
        .map_err(|error| match error {
            ureq::Error::Status(code, response) => {
                let body = response.into_string().unwrap_or_default();
                anyhow!(describe_http_error(code, &body))
            }
            other => anyhow!("连不上：{other}"),
        })?;

    let value: Value = {
        // 非流式响应也可能因为切后台被冻很久，所以同样走"空闲判定"读法，
        // 而不是 ureq 的整条请求总超时（那正是"回到前台就报失败"的根）。
        let never = std::sync::atomic::AtomicBool::new(false);
        let mut reader = BufReader::new(IdleReader::new(
            response.into_reader(),
            &never,
            COMPLETE_IDLE_LIMIT,
        ));
        let mut text = String::new();
        reader.read_to_string(&mut text).context("读取响应失败")?;
        serde_json::from_str(&text).context("响应不是 JSON")?
    };
    let content = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|list| list.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("响应里没有正文内容"))?;

    Ok(content.to_string())
}

#[cfg(test)]
mod stream_integrity_tests {
    use super::*;

    #[test]
    fn stream_payload_tracks_finish_reason_done_and_deltas() {
        let mut outcome = ChatOutcome::default();
        let mut deltas: Vec<(String, String)> = Vec::new();
        let mut on_delta = |kind: &str, text: &str| {
            deltas.push((kind.to_string(), text.to_string()));
        };
        assert!(!apply_stream_payload(
            r#"{"choices":[{"delta":{"reasoning_content":"想"},"finish_reason":null}]}"#,
            &mut outcome,
            &mut on_delta
        ));
        assert!(!apply_stream_payload(
            r#"{"choices":[{"delta":{"content":"正文"},"finish_reason":"length"}]}"#,
            &mut outcome,
            &mut on_delta
        ));
        // 半个 JSON 不应污染结果
        assert!(!apply_stream_payload("{", &mut outcome, &mut on_delta));
        assert_eq!(outcome.thinking, "想");
        assert_eq!(outcome.content, "正文");
        assert_eq!(outcome.finish_reason.as_deref(), Some("length"));
        assert!(!outcome.saw_done, "还没收到 [DONE]");
        assert!(apply_stream_payload("[DONE]", &mut outcome, &mut on_delta));
        assert!(outcome.saw_done);
        assert_eq!(deltas.len(), 2);
    }
}
