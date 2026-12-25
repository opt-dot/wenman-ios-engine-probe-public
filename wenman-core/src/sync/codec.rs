//! 段编码（P1-3）：`w4s` 头 + deflate + base64url + sha256 前 8 字节。
//!
//! ## 为什么要有自己的段格式
//!
//! Telegram 消息正文是字符串；一段同步日志（若干 op 的 JSON）必须：
//! - **可校验**：截断/篡改/串段要在解析阶段就被发现，而不是把半个 JSON 灌进投影；
//! - **可去重**：同一段重发（网络重试）字节必须完全一致，靠 `sha` 判"这是同一段"；
//! - **可诊断**：头部带 partition/dev/seq 区间，出问题时一眼看出是哪个设备哪一段。
//!
//! ## 格式
//!
//! ```text
//! w4s|1|<partition>|<dev>|<first_seq>|<last_seq>|<count>|<sha8>|<base64url(deflate(payload))>
//! ```
//!
//! - `1` 是格式版本；不认识的版本直接报错（不要"尽力解析"）；
//! - `sha8` = `sha256(payload)` 的前 8 字节，小写 hex（16 字符）；
//! - base64 用 URL-safe、无 padding（Telegram 正文里 `+`/`/`/`=` 都容易惹事）；
//! - `partition` / `dev` 不允许出现 `|` 或换行（否则头就分不开了）。
//!
//! ## 边界
//!
//! - 解压上限 [`MAX_PAYLOAD`]：用 `Read::take(MAX+1)` 限制**解压后**的字节数，
//!   防 zip bomb（压缩 10MB 的 0 字节不能把进程 OOM 掉）；
//! - 空 payload 合法（`count=0`，例如"空段"）；
//! - 任何字段/长度不对都返回 [`CodecError`]，不 panic。

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::{Read, Write};

/// 段格式前缀（也用来快速判断"这是不是同步段的正文"）。
pub const SEGMENT_PREFIX: &str = "w4s|";
/// 当前格式版本。
pub const SEGMENT_VERSION: i64 = 1;
/// 解压后的 payload 上限：256KB（远大于一段几千条 op 的实际大小，留足余量）。
pub const MAX_PAYLOAD: usize = 256 * 1024;
/// 单条消息正文的安全上限（Telegram 4096 字符，留出余量与头部）。
pub const MAX_SEGMENT_CHARS: usize = 3_800;
/// `sha8` 的字符数（8 字节 hex）。
pub const SHA8_LEN: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// 前缀不是 `w4s|`
    BadPrefix,
    /// 不认识的版本号
    BadVersion(String),
    /// 字段数量/类型不对（附原因）
    BadField(String),
    BadBase64,
    /// 解压失败（数据损坏/不是 deflate 流）
    BadDeflate(String),
    /// 解压后超过 [`MAX_PAYLOAD`]
    TooLarge,
    /// sha 对不上（截断/篡改/串段）
    BadSha,
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadPrefix => f.write_str("段前缀不是 w4s|"),
            Self::BadVersion(version) => write!(f, "不支持的段版本：{version}"),
            Self::BadField(reason) => write!(f, "段头字段不合法：{reason}"),
            Self::BadBase64 => f.write_str("段正文不是合法的 base64url"),
            Self::BadDeflate(reason) => write!(f, "段解压失败：{reason}"),
            Self::TooLarge => write!(f, "段超过大小上限（正文 {MAX_SEGMENT_CHARS} 字符 / 解压后 {MAX_PAYLOAD} 字节）"),
            Self::BadSha => f.write_str("段 sha 校验失败（内容被截断/篡改）"),
        }
    }
}

impl std::error::Error for CodecError {}

/// 一段同步日志。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentFrame {
    pub partition: String,
    pub dev: String,
    pub first_seq: i64,
    pub last_seq: i64,
    pub count: i64,
    /// 未压缩的业务数据（上层放 JSON op 数组）
    pub payload: Vec<u8>,
}

/// `sha256(bytes)` 的前 8 字节，小写 hex。
pub fn sha8(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(SHA8_LEN);
    for byte in digest.iter().take(8) {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn validate_name(field: &str, value: &str) -> Result<(), CodecError> {
    if value.is_empty() {
        return Err(CodecError::BadField(format!("{field} 不能为空")));
    }
    if value.contains('|') || value.contains('\n') || value.contains('\r') {
        return Err(CodecError::BadField(format!(
            "{field} 不能包含 '|' 或换行：{value:?}"
        )));
    }
    Ok(())
}

/// 编码一段。返回的消息正文可以直接塞进 `LogChannel::send_segment`。
pub fn encode_segment(frame: &SegmentFrame) -> Result<String, CodecError> {
    validate_name("partition", &frame.partition)?;
    validate_name("dev", &frame.dev)?;
    if frame.first_seq < 0 || frame.last_seq < frame.first_seq {
        return Err(CodecError::BadField(format!(
            "seq 区间不合法：{}..{}",
            frame.first_seq, frame.last_seq
        )));
    }
    if frame.count < 0 {
        return Err(CodecError::BadField("count 不能为负".to_string()));
    }

    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&frame.payload)
        .map_err(|error| CodecError::BadDeflate(error.to_string()))?;
    let compressed = encoder
        .finish()
        .map_err(|error| CodecError::BadDeflate(error.to_string()))?;
    let body = URL_SAFE_NO_PAD.encode(&compressed);

    let text = format!(
        "{SEGMENT_PREFIX}{SEGMENT_VERSION}|{}|{}|{}|{}|{}|{}|{}",
        frame.partition,
        frame.dev,
        frame.first_seq,
        frame.last_seq,
        frame.count,
        sha8(&frame.payload),
        body
    );
    // F5：Telegram 单条上限 4096，超过就先在这里拒绝；bus 会减半重封。
    if text.len() > MAX_SEGMENT_CHARS {
        return Err(CodecError::TooLarge);
    }
    Ok(text)
}

/// 解码一段。任何异常都返回错误，**不返回半截数据**。
pub fn decode_segment(text: &str) -> Result<SegmentFrame, CodecError> {
    let rest = text.strip_prefix(SEGMENT_PREFIX).ok_or(CodecError::BadPrefix)?;
    let mut parts = rest.splitn(8, '|');
    let version = parts.next().ok_or(CodecError::BadField("缺版本".to_string()))?;
    if version != SEGMENT_VERSION.to_string() {
        return Err(CodecError::BadVersion(version.to_string()));
    }
    let partition = parts
        .next()
        .ok_or(CodecError::BadField("缺 partition".to_string()))?;
    let dev = parts
        .next()
        .ok_or(CodecError::BadField("缺 dev".to_string()))?;
    validate_name("partition", partition)?;
    validate_name("dev", dev)?;
    let first_seq = parse_i64(parts.next(), "first_seq")?;
    let last_seq = parse_i64(parts.next(), "last_seq")?;
    let count = parse_i64(parts.next(), "count")?;
    let expected_sha = parts
        .next()
        .ok_or(CodecError::BadField("缺 sha".to_string()))?;
    let body = parts
        .next()
        .ok_or(CodecError::BadField("缺 base64 正文".to_string()))?;
    if expected_sha.len() != SHA8_LEN || !expected_sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(CodecError::BadSha);
    }
    if last_seq < first_seq || count < 0 {
        return Err(CodecError::BadField(format!(
            "seq/count 不合法：{first_seq}..{last_seq} count={count}"
        )));
    }

    let compressed = URL_SAFE_NO_PAD
        .decode(body.as_bytes())
        .map_err(|_| CodecError::BadBase64)?;
    let mut decoder = DeflateDecoder::new(compressed.as_slice());
    // 关键：限制**解压后**的大小，防 zip bomb
    let mut payload = Vec::new();
    let mut limited = (&mut decoder).take((MAX_PAYLOAD + 1) as u64);
    limited
        .read_to_end(&mut payload)
        .map_err(|error| CodecError::BadDeflate(error.to_string()))?;
    if payload.len() > MAX_PAYLOAD {
        return Err(CodecError::TooLarge);
    }

    let actual_sha = sha8(&payload);
    if !actual_sha.eq_ignore_ascii_case(expected_sha) {
        return Err(CodecError::BadSha);
    }

    Ok(SegmentFrame {
        partition: partition.to_string(),
        dev: dev.to_string(),
        first_seq,
        last_seq,
        count,
        payload,
    })
}

fn parse_i64(value: Option<&str>, field: &str) -> Result<i64, CodecError> {
    value
        .ok_or_else(|| CodecError::BadField(format!("缺 {field}")))?
        .parse::<i64>()
        .map_err(|_| CodecError::BadField(format!("{field} 不是整数")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(payload: &[u8]) -> SegmentFrame {
        SegmentFrame {
            partition: "video".to_string(),
            dev: "dev-a".to_string(),
            first_seq: 1,
            last_seq: 3,
            count: 3,
            payload: payload.to_vec(),
        }
    }

    #[test]
    fn round_trip_with_chinese_payload() {
        let original = frame("{\"op\":\"title\",\"value\":\"片名\"}".as_bytes());
        let text = encode_segment(&original).expect("encode");
        assert!(text.starts_with("w4s|1|video|dev-a|1|3|3|"));
        let decoded = decode_segment(&text).expect("decode");
        assert_eq!(decoded, original);
    }

    #[test]
    fn empty_payload_is_valid() {
        let mut original = frame(&[]);
        original.count = 0;
        let text = encode_segment(&original).expect("empty encode");
        let decoded = decode_segment(&text).expect("empty decode");
        assert!(decoded.payload.is_empty());
        assert_eq!(decoded.count, 0);
    }

    #[test]
    fn oversized_payload_is_rejected_after_decompression() {
        // 压缩后很小、解压后远超上限：编码允许（上限只约束解码），解码必须报 TooLarge
        let big = vec![b'a'; MAX_PAYLOAD + 1024];
        let mut original = frame(&big);
        original.count = 1;
        let text = encode_segment(&original).expect("encode big");
        assert!(matches!(
            decode_segment(&text),
            Err(CodecError::TooLarge) | Err(CodecError::BadDeflate(_))
        ));
    }

    #[test]
    fn zip_bomb_is_stopped_without_oom() {
        // 10MB 的 0 字节压缩后只有几 KB；解码必须在 MAX+1 处停住并报错
        let bomb = vec![0u8; 10 * 1024 * 1024];
        // 不能走 encode_segment（F5 会先按字符数拒绝），手工拼一个合法头 + 炸弹正文
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&bomb).expect("压缩");
        let compressed = encoder.finish().expect("finish");
        let body = URL_SAFE_NO_PAD.encode(&compressed);
        let text = format!("w4s|1|video|dev-a|1|1|1|{}|{}", sha8(&bomb), body);
        let error = decode_segment(&text).expect_err("必须拒绝");
        assert!(
            matches!(error, CodecError::TooLarge | CodecError::BadDeflate(_)),
            "不能静默截断：{error}"
        );
    }

    #[test]
    fn bad_prefix_and_version() {
        assert_eq!(decode_segment("vmanifest|1|"), Err(CodecError::BadPrefix));
        let text = encode_segment(&frame(b"x")).expect("encode");
        let broken = text.replacen("w4s|1|", "w4s|9|", 1);
        assert!(matches!(
            decode_segment(&broken),
            Err(CodecError::BadVersion(_))
        ));
    }

    #[test]
    fn bad_base64() {
        let text = encode_segment(&frame(b"x")).expect("encode");
        let mut parts: Vec<&str> = text.splitn(9, '|').collect();
        parts[8] = "!!!not-base64!!!";
        assert_eq!(decode_segment(&parts.join("|")), Err(CodecError::BadBase64));
    }

    #[test]
    fn sha_mismatch_is_detected() {
        let text = encode_segment(&frame(b"hello")).expect("encode");
        let mut parts: Vec<&str> = text.splitn(9, '|').collect();
        parts[7] = "0000000000000000";
        assert_eq!(decode_segment(&parts.join("|")), Err(CodecError::BadSha));
    }

    #[test]
    fn truncated_body_is_rejected() {
        let text = encode_segment(&frame(b"hello world")).expect("encode");
        let cut = &text[..text.len() - 4];
        assert!(matches!(
            decode_segment(cut),
            Err(CodecError::BadBase64) | Err(CodecError::BadSha) | Err(CodecError::BadDeflate(_))
        ));
    }

    #[test]
    fn pipe_in_names_is_rejected_at_encode_time() {
        let mut original = frame(b"x");
        original.partition = "video|evil".to_string();
        assert!(matches!(
            encode_segment(&original),
            Err(CodecError::BadField(_))
        ));
    }

    #[test]
    fn field_count_mismatch_is_rejected() {
        assert!(matches!(
            decode_segment("w4s|1|video|dev-a|1"),
            Err(CodecError::BadField(_))
        ));
    }

    #[test]
    fn oversized_segment_text_is_rejected() {
        // 不可压缩的伪随机 payload：压缩后仍然很大，base64 后必然超过 3800 字符
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut payload = Vec::with_capacity(6000);
        for _ in 0..6000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            payload.push((state & 0xff) as u8);
        }
        let mut original = frame(&payload);
        original.count = 1;
        assert_eq!(
            encode_segment(&original),
            Err(CodecError::TooLarge),
            "F5：超过 MAX_SEGMENT_CHARS 必须拒绝"
        );
    }

    #[test]
    fn segment_text_just_below_limit_is_accepted() {
        // 小 payload 一定在限制内；确认上限不会误伤正常段
        let text = encode_segment(&frame(b"hello")).expect("小段应通过");
        assert!(text.len() <= MAX_SEGMENT_CHARS);
    }

    #[test]
    fn sha8_known_vectors() {
        // sha256("") = e3b0c442…，sha256("abc") = ba7816bf…
        assert_eq!(sha8(b""), "e3b0c44298fc1c14");
        assert_eq!(sha8(b"abc"), "ba7816bf8f01cfea");
    }
}
