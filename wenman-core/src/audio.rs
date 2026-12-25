//! 音频资产：容器元数据解析。
//!
//! 零第三方依赖 —— 自己解析 FLAC / MP3 / WAV。
//!
//! ## 为什么不用现成的库
//!
//! 试过 `lofty`，它的过程宏 DLL 被本机 Windows Defender 拦截
//! （`os error 225`，实时保护 + 防篡改都开着，且改排除项需要管理员）。
//! 自己解析反而更透明可控，而且只需读三样东西：技术参数、标签、内嵌封面。
//!
//! ## 实测覆盖（`E:\音频\慢`，2026-10-03）
//!
//! `207/207 全部成功`：FLAC 196 / MP3 10 / WAV 1。
//! 内嵌封面 195/207（94%）、内嵌歌词 201/207。
//!
//! ## 踩过的坑（务必保留）
//!
//! **FLAC `STREAMINFO` 的位打包区是连续的 8 字节（第 10–17 字节）**，
//! 里面依次是 `sample_rate(20) / channels-1(3) / bits-1(5) / total_samples(36)`。
//! 只取 6 字节会导致整体右移错位，表现为 `0Hz / 13bit / 6ch` 这种荒谬值。
//! 这个 bug 实际发生过，测试用例 `streaminfo_bit_packing` 就是为它留的。

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// 一个音频文件的元数据。字段与 `E:\音频\慢` 的实测产出对齐。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AudioMeta {
    pub path: String,
    pub file_name: String,
    pub file_size: u64,
    /// 容器格式：`FLAC` / `MP3` / `WAV`
    pub format: String,

    // ---- 主界面 ----
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track_no: Option<u32>,
    pub track_total: Option<u32>,
    pub disc_no: Option<u32>,
    pub year: Option<u32>,
    pub genre: Option<String>,

    // ---- 技术信息面板 ----
    pub duration_secs: Option<f64>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u8>,
    pub channels: Option<u8>,
    pub bitrate_kbps: Option<u32>,

    // ---- 封面 / 歌词 ----
    pub cover_mime: Option<String>,
    pub cover_bytes: Option<usize>,
    pub lyrics_len: Option<usize>,
}

impl AudioMeta {
    /// 是否 Hi-Res：采样率 > 48kHz 或位深 > 16bit。
    /// UI 上的「Hi-Res」徽章用这个判断。
    pub fn is_hires(&self) -> bool {
        self.sample_rate.map(|r| r > 48_000).unwrap_or(false)
            || self.bit_depth.map(|b| b > 16).unwrap_or(false)
    }

    /// 人类可读的技术信息行，例如 `FLAC · 44100 Hz · 16 bit · 2ch · 836 kbps`
    pub fn tech_line(&self) -> String {
        let mut parts = vec![self.format.clone()];
        if let Some(r) = self.sample_rate {
            parts.push(format!("{r} Hz"));
        }
        if let Some(b) = self.bit_depth {
            parts.push(format!("{b} bit"));
        }
        if let Some(c) = self.channels {
            parts.push(format!("{c}ch"));
        }
        if let Some(k) = self.bitrate_kbps {
            parts.push(format!("{k} kbps"));
        }
        parts.join(" · ")
    }
}

/// 支持的扩展名
pub const AUDIO_EXTS: &[&str] = &["flac", "mp3", "wav"];

/// 这个路径是不是音频文件（按扩展名判断）。
pub fn is_audio_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .map(|e| AUDIO_EXTS.contains(&e.as_str()))
        .unwrap_or(false)
}

/// 解析一个音频文件的元数据。不支持的格式或解析失败返回 `Err`。
pub fn probe(path: &Path) -> Result<AudioMeta, String> {
    let mut m = AudioMeta {
        path: path.to_string_lossy().to_string(),
        file_name: path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or("路径没有文件名")?,
        file_size: std::fs::metadata(path).map_err(|e| e.to_string())?.len(),
        ..Default::default()
    };
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "flac" => parse_flac(path, &mut m)?,
        "mp3" => parse_mp3(path, &mut m)?,
        "wav" => parse_wav(path, &mut m)?,
        other => return Err(format!("不支持的音频格式：{other}")),
    }
    Ok(m)
}

// ============================================================================
// FLAC
// ============================================================================

fn parse_flac(path: &Path, m: &mut AudioMeta) -> Result<(), String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).map_err(|e| e.to_string())?;
    if &magic != b"fLaC" {
        return Err("不是 FLAC（缺 fLaC 魔数）".into());
    }
    m.format = "FLAC".into();

    let mut is_last = false;
    while !is_last {
        let mut hdr = [0u8; 4];
        if f.read_exact(&mut hdr).is_err() {
            break;
        }
        is_last = (hdr[0] & 0x80) != 0;
        let block_type = hdr[0] & 0x7f;
        let len = ((hdr[1] as usize) << 16) | ((hdr[2] as usize) << 8) | (hdr[3] as usize);
        let mut body = vec![0u8; len];
        if f.read_exact(&mut body).is_err() {
            break;
        }
        match block_type {
            0 => parse_streaminfo(&body, m),
            4 => parse_vorbis_comment(&body, m),
            6 => parse_flac_picture(&body, m),
            _ => {}
        }
    }
    compute_bitrate(m);
    Ok(())
}

/// FLAC `STREAMINFO`。
///
/// 第 10–17 字节是**连续 8 字节**的位打包区（总 64 bit）：
/// `sample_rate(20) | channels-1(3) | bits-1(5) | total_samples(36)`
fn parse_streaminfo(b: &[u8], m: &mut AudioMeta) {
    if b.len() < 34 {
        return;
    }
    let v = u64::from_be_bytes([b[10], b[11], b[12], b[13], b[14], b[15], b[16], b[17]]);
    let sample_rate = (v >> 44) & 0xF_FFFF;
    let channels = ((v >> 41) & 0x7) + 1;
    let bits = ((v >> 36) & 0x1F) + 1;
    let total_samples = v & 0xF_FFFF_FFFF;

    m.sample_rate = Some(sample_rate as u32);
    m.channels = Some(channels as u8);
    m.bit_depth = Some(bits as u8);
    if sample_rate > 0 && total_samples > 0 {
        m.duration_secs = Some(total_samples as f64 / sample_rate as f64);
    }
}

/// Vorbis comment：`vendor` + 若干 `KEY=VALUE`
fn parse_vorbis_comment(b: &[u8], m: &mut AudioMeta) {
    let mut p = 0usize;

    fn rd32(b: &[u8], p: &mut usize) -> Option<u32> {
        if *p + 4 > b.len() {
            return None;
        }
        let v = u32::from_le_bytes([b[*p], b[*p + 1], b[*p + 2], b[*p + 3]]);
        *p += 4;
        Some(v)
    }
    fn rdstr(b: &[u8], p: &mut usize) -> Option<String> {
        let n = rd32(b, p)? as usize;
        if *p + n > b.len() {
            return None;
        }
        let s = String::from_utf8_lossy(&b[*p..*p + n]).to_string();
        *p += n;
        Some(s)
    }

    let _vendor = rdstr(b, &mut p);
    let count = match rd32(b, &mut p) {
        Some(c) => c,
        None => return,
    };

    for _ in 0..count {
        let item = match rdstr(b, &mut p) {
            Some(s) => s,
            None => break,
        };
        let (k, v) = match item.split_once('=') {
            Some(kv) => kv,
            None => continue,
        };
        let key = k.to_ascii_uppercase();
        let val = v.trim().to_string();
        if val.is_empty() {
            continue;
        }
        apply_tag(&key, &val, m);
    }
}

/// 标签键 → 字段。FLAC 与 ID3 的键名不同，这里统一处理。
fn apply_tag(key: &str, val: &str, m: &mut AudioMeta) {
    match key {
        "TITLE" => m.title = Some(val.to_string()),
        "ARTIST" => m.artist = Some(val.to_string()),
        "ALBUM" => m.album = Some(val.to_string()),
        "ALBUMARTIST" | "ALBUM_ARTIST" | "ALBUM ARTIST" => {
            m.album_artist = Some(val.to_string())
        }
        "GENRE" => m.genre = Some(val.to_string()),
        "TRACKNUMBER" => {
            let (a, t) = split_num(val);
            m.track_no = a;
            if t.is_some() {
                m.track_total = t;
            }
        }
        "TRACKTOTAL" | "TOTALTRACKS" => m.track_total = val.parse().ok(),
        "DISCNUMBER" => m.disc_no = split_num(val).0,
        "DATE" | "YEAR" => {
            if m.year.is_none() {
                m.year = parse_year(val);
            }
        }
        "LYRICS" | "UNSYNCEDLYRICS" | "UNSYNCED LYRICS" => m.lyrics_len = Some(val.len()),
        _ => {}
    }
}

/// `"3/12"` → `(Some(3), Some(12))`
fn split_num(v: &str) -> (Option<u32>, Option<u32>) {
    match v.split_once('/') {
        Some((a, b)) => (a.trim().parse().ok(), b.trim().parse().ok()),
        None => (v.trim().parse().ok(), None),
    }
}

/// 从 `2024` / `2024-05-01` / `2024/05` 里取年份。
fn parse_year(v: &str) -> Option<u32> {
    v.split(['-', '/'])
        .next()
        .and_then(|y| y.trim().parse::<u32>().ok())
        .filter(|y| (1000..=2999).contains(y))
}

/// FLAC `PICTURE` 块。只保留第一个（通常是 front cover）。
fn parse_flac_picture(b: &[u8], m: &mut AudioMeta) {    let mut p = 0usize;
    fn rd32(b: &[u8], p: &mut usize) -> Option<u32> {
        if *p + 4 > b.len() {
            return None;
        }
        let v = u32::from_be_bytes([b[*p], b[*p + 1], b[*p + 2], b[*p + 3]]);
        *p += 4;
        Some(v)
    }

    let _pic_type = rd32(b, &mut p);
    let mime_len = match rd32(b, &mut p) {
        Some(v) => v as usize,
        None => return,
    };
    if p + mime_len > b.len() {
        return;
    }
    let mime = String::from_utf8_lossy(&b[p..p + mime_len]).to_string();
    p += mime_len;

    let desc_len = match rd32(b, &mut p) {
        Some(v) => v as usize,
        None => return,
    };
    p += desc_len;
    if p + 16 > b.len() {
        return;
    }
    p += 16; // width / height / depth / colors

    let data_len = match rd32(b, &mut p) {
        Some(v) => v as usize,
        None => return,
    };
    if p + data_len > b.len() {
        return;
    }
    if m.cover_bytes.is_none() {
        m.cover_mime = Some(if mime.is_empty() { "image/unknown".into() } else { mime });
        m.cover_bytes = Some(data_len);
    }
}

fn compute_bitrate(m: &mut AudioMeta) {
    if let Some(d) = m.duration_secs {
        if d > 0.0 && m.file_size > 0 {
            m.bitrate_kbps = Some(((m.file_size as f64 * 8.0) / d / 1000.0) as u32);
        }
    }
}

// ============================================================================
// MP3：ID3v2 + 第一个 MPEG 帧头
// ============================================================================

fn parse_mp3(path: &Path, m: &mut AudioMeta) -> Result<(), String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut head = [0u8; 10];
    f.read_exact(&mut head).map_err(|e| e.to_string())?;
    m.format = "MP3".into();

    let mut audio_start = 0u64;
    if &head[0..3] == b"ID3" {
        let sz = ((head[6] as u64 & 0x7f) << 21)
            | ((head[7] as u64 & 0x7f) << 14)
            | ((head[8] as u64 & 0x7f) << 7)
            | (head[9] as u64 & 0x7f);
        audio_start = 10 + sz;
        f.seek(SeekFrom::Start(10)).ok();
        let mut tag = vec![0u8; sz.min(4 * 1024 * 1024) as usize];
        if f.read_exact(&mut tag).is_ok() {
            // 版本号在 head[3]：3 = ID3v2.3（帧长普通大端），4 = ID3v2.4（synchsafe）
            parse_id3v2(&tag, head[3], m);
        }
    }

    // 扫第一个有效帧头，拿采样率/位率/声道
    f.seek(SeekFrom::Start(audio_start)).ok();
    let mut buf = vec![0u8; 8192];
    let n = f.read(&mut buf).unwrap_or(0);
    for i in 0..n.saturating_sub(4) {
        if buf[i] == 0xFF && (buf[i + 1] & 0xE0) == 0xE0 {
            let ver = (buf[i + 1] >> 3) & 0x03;
            let layer = (buf[i + 1] >> 1) & 0x03;
            let br_idx = (buf[i + 2] >> 4) & 0x0F;
            let sr_idx = (buf[i + 2] >> 2) & 0x03;
            if ver != 1 && layer != 0 && br_idx != 0 && br_idx != 15 && sr_idx != 3 {
                let v1 = [44100u32, 48000, 32000];
                let v2 = [22050u32, 24000, 16000];
                let sr = match ver {
                    3 => v1[sr_idx as usize],
                    2 => v2[sr_idx as usize],
                    _ => v1[sr_idx as usize] / 2,
                };
                m.sample_rate = Some(sr);
                m.channels = Some(if ((buf[i + 3] >> 6) & 0x03) == 3 { 1 } else { 2 });
                let br1 = [0u32, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
                let br2 = [0u32, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
                if layer == 1 {
                    m.bitrate_kbps = Some(if ver == 3 {
                        br1[br_idx as usize]
                    } else {
                        br2[br_idx as usize]
                    });
                }
                break;
            }
        }
    }

    if let Some(br) = m.bitrate_kbps {
        if br > 0 {
            let audio = m.file_size.saturating_sub(audio_start);
            m.duration_secs = Some(audio as f64 * 8.0 / (br as f64 * 1000.0));
        }
    }

    /* ========================================================================
       ID3v1 回退（**ID3v2 永远优先**，只在上面没读到该字段时才填）
       ========================================================================

       真机证据（`_ak/真实曲库夹具与元数据审计.md` §6.2 / §10.6）：
       `无地自容 - 黑豹乐队.mp3` 的流派库里是空，而"Blues" **只在 ID3v1 尾块**
       —— 实测该文件 `TCON` 三个字节在整个 ID3v2 区里都不存在，
       尾块 genre 索引 = 0 = Blues。老 MP3（尤其 ID3v2 只写了部分字段的）
       把流派/年份塞在尾块里是常见形态。

       ⚠️ 只读**最后 128 字节**，不扫全文件（ID3v1 规范就是固定位置）。
       ⚠️ 本步骤**不覆盖**任何 ID3v2 已经读到的字段（见 `parse_id3v1` 的注释）。 */
    if m.file_size >= 128 {
        if f.seek(SeekFrom::End(-128)).is_ok() {
            let mut tail = [0u8; 128];
            if f.read_exact(&mut tail).is_ok() {
                parse_id3v1(&tail, m);
            }
        }
    }
    Ok(())
}

/// ID3v2 帧长的两种编码方式，**必须看版本决定**。
///
/// ⚠️ 这里踩过一个真实的坑（2026-10-03，`E:\音频\慢\无地自容 - 黑豹乐队.mp3`）：
///
/// - **ID3v2.3**：帧长是普通大端（`u32::from_be_bytes`）
/// - **ID3v2.4**：帧长是 synchsafe（每字节只用低 7 位）
///
/// 我一开始为了"兼容两种"写成"synchsafe 放得下就用 synchsafe"，
/// 结果在那个 v2.3 文件上：`USLT` 的真实长度是 **2702**，而按 synchsafe 解出来是 **1294**
/// —— 1294 当然"放得下"，于是跳错位置，落进 USLT 的正文里当成帧头，
/// 后面真正的 `APIC`（69239 字节封面）**就此被跳过**。
/// 表现是"这个文件明明有封面，却报告没有"。
///
/// 正确做法：**先按版本选**；版本认不出来（不是 3 也不是 4）才退化成"哪个放得下用哪个"。
fn id3_frame_size(version: u8, raw: [u8; 4], remaining: usize) -> usize {
    let plain = u32::from_be_bytes(raw) as usize;
    let sync = ((raw[0] as usize & 0x7f) << 21)
        | ((raw[1] as usize & 0x7f) << 14)
        | ((raw[2] as usize & 0x7f) << 7)
        | (raw[3] as usize & 0x7f);
    match version {
        4 => sync,
        3 => plain,
        // 版本未知：谁放得下用谁（至少不会因为"跳过头"而崩）
        _ => {
            if plain <= remaining {
                plain
            } else {
                sync
            }
        }
    }
}

/// ID3v1 流派索引表 —— **0..79 是官方那张表，80..147 是 Winamp 扩展**。
///
/// ## 为什么必须把表写全（不许瞎猜名字）
///
/// ID3v1 的流派字段只有 **1 个字节**（尾块偏移 127），存的是**索引号**而不是名字。
/// 索引表**不在文件里**，必须自己带 —— 所以这张表就是"读对流派"的全部依据。
///
/// 出处（逐段核对过）：
/// * **0..79**：ID3v1 规范原文那张表（`Blues` 是 0、`Hard Rock` 是 79）。
/// * **80..147**：Winamp 1.91 的扩展（`Metal` 之后那一段：`Folk`=80 … `Synthpop`=147）。
/// * **148..191**：另有一说是"Winamp 5.6 再扩"，但**我没有拿到可信的对照表** ——
///   所以**故意不写**：落在这一段时返回 `None`（宁可不给流派，也不编一个名字）。
/// * **255**：ID3v1 里表示"**没有流派**"（不是 255 号的流派）。
///   实测夹具 `郝云 - 活着 [mqms2].mp3` 的尾块就是 255 ⇒ 正确行为是不给流派。
///
/// ⚠️ 上面的下标必须与表顺序**逐条**对上；改表就是改协议，别凭印象增删。
pub const ID3V1_GENRES: [&str; 148] = [
    /* 0 */ "Blues", "Classic Rock", "Country", "Dance", "Disco", "Funk", "Grunge", "Hip-Hop",
    /* 8 */ "Jazz", "Metal", "New Age", "Oldies", "Other", "Pop", "R&B", "Rap",
    /* 16 */ "Reggae", "Rock", "Techno", "Industrial", "Alternative", "Ska", "Death Metal",
    "Pranks",
    /* 24 */ "Soundtrack", "Euro-Techno", "Ambient", "Trip-Hop", "Vocal", "Jazz+Funk",
    "Fusion", "Trance",
    /* 32 */ "Classical", "Instrumental", "Acid", "House", "Game", "Sound Clip", "Gospel",
    "Noise",
    /* 40 */ "AlternRock", "Bass", "Soul", "Punk", "Space", "Meditative", "Instrumental Pop",
    "Instrumental Rock",
    /* 48 */ "Ethnic", "Gothic", "Darkwave", "Techno-Industrial", "Electronic", "Pop-Folk",
    "Eurodance", "Dream",
    /* 56 */ "Southern Rock", "Comedy", "Cult", "Gangsta", "Top 40", "Christian Rap",
    "Pop/Funk", "Jungle",
    /* 64 */ "Native American", "Cabaret", "New Wave", "Psychadelic", "Rave", "Showtunes",
    "Trailer", "Lo-Fi",
    /* 72 */ "Tribal", "Acid Punk", "Acid Jazz", "Polka", "Retro", "Musical", "Rock & Roll",
    "Hard Rock",
    /* 80 — Winamp 扩展 */ "Folk", "Folk-Rock", "National Folk", "Swing", "Fast Fusion",
    "Bebob", "Latin", "Revival",
    /* 88 */ "Celtic", "Bluegrass", "Avantgarde", "Gothic Rock", "Progressive Rock",
    "Psychedelic Rock", "Symphonic Rock", "Slow Rock",
    /* 96 */ "Big Band", "Chorus", "Easy Listening", "Acoustic", "Humour", "Speech", "Chanson",
    "Opera",
    /* 104 */ "Chamber Music", "Sonata", "Symphony", "Booty Bass", "Primus", "Porn Groove",
    "Satire", "Slow Jam",
    /* 112 */ "Club", "Tango", "Samba", "Folklore", "Ballad", "Power Ballad", "Rhythmic Soul",
    "Freestyle",
    /* 120 */ "Duet", "Punk Rock", "Drum Solo", "A capella", "Euro-House", "Dance Hall",
    "Goa", "Drum & Bass",
    /* 128 */ "Club-House", "Hardcore", "Terror", "Indie", "BritPop", "Negerpunk", "Polsk Punk",
    "Beat",
    /* 136 */ "Christian Gangsta Rap", "Heavy Metal", "Black Metal", "Crossover",
    "Contemporary Christian", "Christian Rock", "Merengue", "Salsa",
    /* 144 */ "Thrash Metal", "Anime", "JPop", "Synthpop",
];

/// 由 ID3v1 的流派字节取名字。
///
/// * `255` → `None`（ID3v1 里表示"没有流派"，**不是**第 255 号流派）
/// * `0..=147` → 查 [`ID3V1_GENRES`]
/// * `148..=254` → `None`（那一段我没有可信对照表 —— **宁可不给，也不编名字**，标 ⚠️）
pub fn id3v1_genre_name(index: u8) -> Option<&'static str> {
    match index {
        255 => None,
        i if (i as usize) < ID3V1_GENRES.len() => Some(ID3V1_GENRES[i as usize]),
        _ => None,
    }
}

/// 解析 **ID3v1** 尾块（最后 128 字节）。
///
/// 布局（**偏移是固定的**，出处：ID3v1 / ID3v1.1 规范）：
///
/// | 偏移 | 长度 | 含义 |
/// |---|---|---|
/// | 0 | 3 | `TAG` 魔数 |
/// | 3 | 30 | title |
/// | 33 | 30 | artist |
/// | 63 | 30 | album |
/// | 93 | 4 | year（4 个 ASCII 数字） |
/// | 97 | 30 | comment（**ID3v1.1 里最后一个字节改成 track**） |
/// | 125 | 1 | comment 的第 28 字节：`0` ⇒ 这是 ID3v1.1（track 有效） |
/// | 126 | 1 | track（仅 ID3v1.1；`0` = 无） |
/// | 127 | 1 | genre 索引（见 [`id3v1_genre_name`]） |
///
/// ## ⚠️⚠️ ID3v2 永远优先 —— 本函数只填"还空着"的字段
///
/// 这是这个函数最重要的行为约定：老 MP3 常常**两个标签块都有**（实测
/// `郝云 - 活着 [mqms2].mp3` 就是 v2.3 + ID3v1.1），而 ID3v1 是**退化**的
/// （latin-1 单字节编码、流派只有索引、没有专辑艺术家/碟号）。
/// 让它覆盖 ID3v2 只会把好标签弄坏 ⇒ **逐字段 `is_none()` 才填**。
///
/// ⚠️ 另一个已知退化（**不修，记在这里**）：ID3v1 的文本是 **latin-1 单字节**，
/// 中文 MP3 里常见"用 GBK 字节塞进 latin-1 字段"（实测 `无地自容 - 黑豹乐队.mp3`
/// 的尾块 title 是 `ÎÞµØ×ÔÈÝ` = "无地自容" 的 GBK 字节）。
/// 本函数按 latin-1 解出**乱码也不修正** —— 因为：
///   ① 这种文件 ID3v2 通常有正确值，走不到这条回退；
///   ② 猜编码（GBK/Big5/Shift-JIS…）是另一个量级的事，且猜错更糟。
/// 所以：**只在 ID3v2 完全没有该字段时才可能出现乱码回退值**，且我们不做猜测。
pub fn parse_id3v1(tail: &[u8], m: &mut AudioMeta) {
    if tail.len() < 128 || &tail[0..3] != b"TAG" {
        return;
    }
    let text = |from: usize, to: usize| -> Option<String> {
        let raw = &tail[from..to];
        // ID3v1 的字符串以 NUL 结尾，**也可能用空格补齐** → 两种都要剪掉
        let end = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
        let trimmed = &raw[..end];
        let value = String::from_utf8_lossy(trimmed).trim().to_string();
        if value.is_empty() {
            None
        } else {
            Some(value)
        }
    };
    let put = |slot: &mut Option<String>, value: Option<String>| {
        if slot.is_none() {
            *slot = value;
        }
    };

    put(&mut m.title, text(3, 33));
    put(&mut m.artist, text(33, 63));
    put(&mut m.album, text(63, 93));

    // 年份：4 个 ASCII 数字。**只在 ID3v2 没给出年份时**才考虑。
    if m.year.is_none() {
        if let Some(raw) = text(93, 97) {
            m.year = raw.parse::<u32>().ok().filter(|v| (1000..=9999).contains(v));
        }
    }
    // 曲号：**ID3v1.1 才有**（判据是 comment 的第 28 字节为 0），且 1..=255 才有效
    if m.track_no.is_none() && tail[125] == 0 {
        let track = tail[126];
        if track != 0 {
            m.track_no = Some(track as u32);
        }
    }
    // 流派：索引号 → 查表；查不到就是不给（**不编名字**）
    if m.genre.is_none() {
        m.genre = id3v1_genre_name(tail[127]).map(str::to_string);
    }
}

/// 解析 ID3v2 标签。`version` 是 major 版本号（3 = v2.3，4 = v2.4）。
fn parse_id3v2(b: &[u8], version: u8, m: &mut AudioMeta) {
    let mut p = 0usize;
    while p + 10 <= b.len() {
        let id = &b[p..p + 4];
        if id == [0, 0, 0, 0] {
            break;
        }
        let sz = id3_frame_size(version, [b[p + 4], b[p + 5], b[p + 6], b[p + 7]], b.len() - p - 10);
        if p + 10 + sz > b.len() {
            break;
        }
        let body = &b[p + 10..p + 10 + sz];
        let name = String::from_utf8_lossy(id).to_string();
        match name.as_str() {
            "TIT2" => m.title = decode_id3_text(body),
            "TPE1" => m.artist = decode_id3_text(body),
            "TPE2" => m.album_artist = decode_id3_text(body),
            "TALB" => m.album = decode_id3_text(body),
            "TCON" => m.genre = decode_id3_text(body),
            "TRCK" => {
                if let Some(t) = decode_id3_text(body) {
                    let (a, tot) = split_num(&t);
                    m.track_no = a;
                    m.track_total = tot;
                }
            }
            "TPOS" => {
                if let Some(t) = decode_id3_text(body) {
                    m.disc_no = split_num(&t).0;
                }
            }
            "TDRC" | "TYER" => {
                if let Some(t) = decode_id3_text(body) {
                    m.year = parse_year(&t);
                }
            }
            "USLT" | "SYLT" => m.lyrics_len = Some(body.len()),
            "APIC" => {
                if m.cover_bytes.is_none() {
                    if let Some((mime, len)) = parse_apic(body) {
                        m.cover_mime = Some(mime);
                        m.cover_bytes = Some(len);
                    }
                }
            }
            _ => {}
        }
        p += 10 + sz;
    }
}

/// ID3 文本帧：编码字节 + 文本
fn decode_id3_text(b: &[u8]) -> Option<String> {
    if b.is_empty() {
        return None;
    }
    let enc = b[0];
    let raw = &b[1..];
    let s = match enc {
        0 => raw.iter().map(|&c| c as char).collect::<String>(),
        1 => decode_utf16(raw, true),
        2 => decode_utf16(raw, false),
        _ => String::from_utf8_lossy(raw).to_string(),
    };
    let t = s.trim_matches('\0').trim().to_string();
    if t.is_empty() {
        None
    } else {
        Some(t)
    }
}

fn decode_utf16(b: &[u8], bom: bool) -> String {
    let mut units: Vec<u16> = b
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    if bom && !units.is_empty() {
        if units[0] == 0xFEFF {
            units.remove(0);
        } else if units[0] == 0xFFFE {
            units.remove(0);
            return String::from_utf16_lossy(
                &units.iter().map(|u| u.swap_bytes()).collect::<Vec<_>>(),
            );
        }
    }
    String::from_utf16_lossy(&units)
}

/// APIC：编码 + MIME + `\0` + 类型 + 描述 + `\0` + 图片数据
fn parse_apic(b: &[u8]) -> Option<(String, usize)> {
    if b.len() < 4 {
        return None;
    }
    let enc = b[0];
    let mut p = 1usize;
    let mime_end = b[p..].iter().position(|&c| c == 0)? + p;
    let mime = String::from_utf8_lossy(&b[p..mime_end]).to_string();
    p = mime_end + 1;
    if p >= b.len() {
        return None;
    }
    p += 1; // picture type
    if enc == 1 || enc == 2 {
        loop {
            if p + 2 > b.len() {
                return None;
            }
            if b[p] == 0 && b[p + 1] == 0 {
                p += 2;
                break;
            }
            p += 2;
        }
    } else {
        let d_end = b[p..].iter().position(|&c| c == 0)? + p;
        p = d_end + 1;
    }
    if p >= b.len() {
        return None;
    }
    Some((if mime.is_empty() { "image/jpeg".into() } else { mime }, b.len() - p))
}

// ============================================================================
// WAV：RIFF
// ============================================================================

fn parse_wav(path: &Path, m: &mut AudioMeta) -> Result<(), String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hdr = [0u8; 12];
    f.read_exact(&mut hdr).map_err(|e| e.to_string())?;
    if &hdr[0..4] != b"RIFF" || &hdr[8..12] != b"WAVE" {
        return Err("不是 WAV".into());
    }
    m.format = "WAV".into();

    loop {
        let mut ch = [0u8; 8];
        if f.read_exact(&mut ch).is_err() {
            break;
        }
        let id = [ch[0], ch[1], ch[2], ch[3]];
        let sz = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]) as u64;
        match &id {
            b"fmt " => {
                let mut b = vec![0u8; sz.min(64) as usize];
                f.read_exact(&mut b).ok();
                if b.len() >= 16 {
                    m.channels = Some(u16::from_le_bytes([b[2], b[3]]) as u8);
                    m.sample_rate = Some(u32::from_le_bytes([b[4], b[5], b[6], b[7]]));
                    m.bit_depth = Some(u16::from_le_bytes([b[14], b[15]]) as u8);
                }
                if sz > 64 {
                    f.seek(SeekFrom::Current((sz - 64) as i64)).ok();
                }
            }
            b"data" => {
                if let (Some(r), Some(c), Some(bits)) = (m.sample_rate, m.channels, m.bit_depth) {
                    m.duration_secs =
                        Some(sz as f64 / (r as f64 * c as f64 * (bits as f64 / 8.0)));
                }
                let skip = if sz % 2 == 1 { sz + 1 } else { sz };
                if f.seek(SeekFrom::Current(skip as i64)).is_err() {
                    break;
                }
            }
            // `id3 ` / `ID3 `：WAV 里嵌的**一整个 ID3v2 标签**（头 10 字节 + 帧），
            // 和 MP3 里那个是同一套字节布局 —— 直接复用 `parse_id3v2`，别再写一份。
            //
            // 真事故（真机夹具 `/sdcard/Music/我的音乐/梁博-苦与乐.wav`，实测）：
            // 这个文件的标签就只在 `id3 ` 块里，而这里原来把它当"不认识的块"跳过，
            // 于是 TIT2/TPE1 全丢 —— 界面显示的是**文件名**「梁博-苦与乐」、
            // 艺术家空，而文件里明明写着「苦与乐」/「梁博」。
            // 上游 recorder 很常见这个形态：`data` 在前、`LIST`+`id3 ` 吊在文件末尾，
            // 所以这个分支必须能被走到（上面主循环本来就是顺序 seek，会走到）。
            b"ID3 " | b"id3 " => {
                // 和 MP3 那一路同一个上限：标签再大也不该把内存吃穿
                let take = (sz.min(4 * 1024 * 1024)) as usize;
                let mut body = vec![0u8; take];
                if f.read_exact(&mut body).is_ok() && body.len() >= 10 && &body[0..3] == b"ID3" {
                    // `parse_id3v2` 的口径和 parse_mp3 一致：传 10 字节头**之后**的帧区，
                    // 版本号取 head[3]（3 = v2.3 普通大端帧长，4 = v2.4 synchsafe）
                    parse_id3v2(&body[10..], body[3], m);
                }
                let rest = sz.saturating_sub(take as u64);
                if rest > 0 {
                    f.seek(SeekFrom::Current(rest as i64)).ok();
                }
                // RIFF 块要按偶数字节对齐
                if sz % 2 == 1 {
                    f.seek(SeekFrom::Current(1)).ok();
                }
            }
            _ => {
                let skip = if sz % 2 == 1 { sz + 1 } else { sz };
                if f.seek(SeekFrom::Current(skip as i64)).is_err() {
                    break;
                }
            }
        }
    }
    compute_bitrate(m);
    Ok(())
}

// ============================================================================
// 封面：取出内嵌图片的**字节**
// ============================================================================
//
// `AudioMeta` 里只有 `cover_bytes: Option<usize>`（**长度**，不是数据）——
// 那对"这张专辑有没有封面"够用，但界面上要**显示**封面就必须拿到字节。
// 所以这一步单独做，`probe()` 的签名不动（它已经被各处用着）。
//
// 为什么重新读一遍文件、而不是让 probe 顺带返回：probe 是给"扫描 207 个文件"
// 用的，把几十 KB 的图片全塞进返回值会让那一步的内存和耗时都变难看。
// 封面是"要用的时候才取一张"，分开更合理。

/// 取出音频文件里内嵌封面的字节。
///
/// 返回 `Ok(None)` = **这个文件本来就没有封面**（不是失败）。
/// 认不出容器格式或文件坏了才返回 `Err`。
pub fn cover_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "flac" => flac_cover_bytes(path),
        "mp3" => mp3_cover_bytes(path),
        "wav" => wav_cover_bytes(path),
        _ => Ok(None),
    }
}

/// 这个文件里的封面是什么 MIME（拿不到就 None）。UI 存盘时要用它定扩展名。
pub fn cover_mime(path: &Path) -> Option<String> {
    probe(path).ok().and_then(|meta| meta.cover_mime)
}

/// FLAC：找 `PICTURE`(type 6) 块，按规范切出图片数据。
fn flac_cover_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    if data.len() < 8 || &data[0..4] != b"fLaC" {
        return Err("不是 FLAC".into());
    }
    let mut p = 4usize;
    loop {
        if p + 4 > data.len() {
            return Ok(None);
        }
        let last = (data[p] & 0x80) != 0;
        let btype = data[p] & 0x7f;
        let len =
            ((data[p + 1] as usize) << 16) | ((data[p + 2] as usize) << 8) | (data[p + 3] as usize);
        p += 4;
        if p + len > data.len() {
            return Ok(None);
        }
        if btype == 6 {
            let b = &data[p..p + len];
            if b.len() < 8 {
                return Ok(None);
            }
            // PICTURE: type(4) mime_len(4) mime desc_len(4) desc w/h/depth/colors(16) data_len(4) data
            let mut q = 4usize;
            let mime_len = u32::from_be_bytes([b[q], b[q + 1], b[q + 2], b[q + 3]]) as usize;
            q += 4 + mime_len;
            if q + 4 > b.len() {
                return Ok(None);
            }
            let desc_len = u32::from_be_bytes([b[q], b[q + 1], b[q + 2], b[q + 3]]) as usize;
            q += 4 + desc_len + 16;
            if q + 4 > b.len() {
                return Ok(None);
            }
            let dlen = u32::from_be_bytes([b[q], b[q + 1], b[q + 2], b[q + 3]]) as usize;
            q += 4;
            if q + dlen > b.len() {
                return Ok(None);
            }
            return Ok(Some(b[q..q + dlen].to_vec()));
        }
        if last {
            return Ok(None);
        }
        p += len;
    }
}

/// MP3：在 ID3v2 里找 `APIC` 帧，切出图片数据。
fn mp3_cover_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    Ok(id3_cover_bytes(&data))
}

/// 从 ID3v2 标签字节（完整标签，含 ID3 头）里找 APIC 帧。
fn id3_cover_bytes(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 10 || &data[0..3] != b"ID3" {
        return None;
    }
    // ⚠️ 版本号必须传下去：帧长在 v2.3 是普通大端、v2.4 是 synchsafe。
    // 见 `id3_frame_size` 的注释 —— 这里就是那个 bug 栽的地方。
    let version = data[3];
    let tag_size = ((data[6] as usize & 0x7f) << 21)
        | ((data[7] as usize & 0x7f) << 14)
        | ((data[8] as usize & 0x7f) << 7)
        | (data[9] as usize & 0x7f);
    let end = (10 + tag_size).min(data.len());
    let tag = &data[10..end];

    let mut p = 0usize;
    while p + 10 <= tag.len() {
        let id = &tag[p..p + 4];
        if id == [0, 0, 0, 0] {
            break;
        }
        let size = id3_frame_size(
            version,
            [tag[p + 4], tag[p + 5], tag[p + 6], tag[p + 7]],
            tag.len() - p - 10,
        );
        if p + 10 + size > tag.len() {
            break;
        }
        if id == b"APIC" {
            let body = &tag[p + 10..p + 10 + size];
            return apic_image_bytes(body);
        }
        p += 10 + size;
    }
    None
}

/// WAV 里的 ID3v2 标签（可选 `id3 `/`ID3 ` 块）→ APIC 图片字节。
fn wav_cover_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    Ok(wav_id3_tag(&data).and_then(id3_cover_bytes))
}

/// 在 RIFF/WAVE 里按块找到 `id3 `/`ID3 ` 块，返回完整 ID3v2 标签字节。
fn wav_id3_tag(data: &[u8]) -> Option<&[u8]> {
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return None;
    }
    let mut p = 12usize;
    while p + 8 <= data.len() {
        let id = &data[p..p + 4];
        let size = u32::from_le_bytes([data[p + 4], data[p + 5], data[p + 6], data[p + 7]]) as usize;
        let start = p + 8;
        let end = start.saturating_add(size).min(data.len());
        let body = &data[start..end];
        if (id == b"id3 " || id == b"ID3 ") && body.starts_with(b"ID3") {
            return Some(body);
        }
        let step = 8usize.checked_add(size)?.checked_add(size & 1)?;
        p = p.checked_add(step)?;
    }
    None
}

/// APIC 帧体 → 图片字节。
///
/// 布局：`编码(1) MIME(以 \0 结尾) 图片类型(1) 描述(以 \0 结尾，编码决定单/双字节) 图片数据`
fn apic_image_bytes(b: &[u8]) -> Option<Vec<u8>> {
    if b.len() < 4 {
        return None;
    }
    let enc = b[0];
    let mut p = 1usize;
    // MIME 永远是 latin1 + \0
    let mime_end = b[p..].iter().position(|&c| c == 0)? + p;
    p = mime_end + 1;
    if p >= b.len() {
        return None;
    }
    p += 1; // 图片类型
    if enc == 1 || enc == 2 {
        // UTF-16：描述以双字节 \0\0 结尾
        loop {
            if p + 2 > b.len() {
                return None;
            }
            if b[p] == 0 && b[p + 1] == 0 {
                p += 2;
                break;
            }
            p += 2;
        }
    } else {
        let desc_end = b[p..].iter().position(|&c| c == 0)? + p;
        p = desc_end + 1;
    }
    if p >= b.len() {
        return None;
    }
    Some(b[p..].to_vec())
}

// ============================================================================
// 歌词
// ============================================================================

/// 读内嵌歌词正文。
///
/// ## 为什么单独做一个函数（而不是塞进 `AudioMeta`）
///
/// 和封面同一个理由：歌词正文可能有几 KB，而 `AudioMeta` 会被
/// `scan_dir` 一次性读几百份、序列化进扫描报告。所以探测阶段只记
/// `lyrics_len`（`parse_vorbis_comment` / `parse_id3v2` 已经在做），
/// **导入时要正文的时候再按需读一次**。
///
/// ## 来源
///
/// | 容器 | 位置 | 键 |
/// |---|---|---|
/// | FLAC / OGG | Vorbis comment | `LYRICS` / `UNSYNCEDLYRICS` / `UNSYNCED LYRICS` |
/// | MP3 | ID3v2 | `USLT`（非同步歌词，带语言码 + 描述串）/ `SYLT`（同步歌词，暂不支持） |
/// | WAV | `id3 ` chunk | 与 MP3 相同的 ID3v2 `USLT` |
///
/// 实测素材 `E:\音频\慢`：**207 个文件里 201 个有内嵌歌词**（96%）。
///
/// ⚠️ 不读外挂歌词：同目录那 164 个 `.qrc` 是**加密**格式，
/// 想解析它就得实现 QQ 音乐的专有解密，不值得（原版也是走在线歌词服务补的）。
pub fn lyrics(path: &Path) -> Result<Option<String>, String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "flac" => Ok(flac_lyrics(&data)),
        "mp3" => Ok(mp3_lyrics(&data)),
        "wav" => Ok(wav_id3_tag(&data).and_then(mp3_lyrics)),
        _ => Ok(None),
    }
}

/// FLAC：遍历 metadata block，在 VORBIS_COMMENT（type 4）里找歌词键。
fn flac_lyrics(data: &[u8]) -> Option<String> {
    if data.len() < 8 || &data[0..4] != b"fLaC" {
        return None;
    }
    let mut p = 4usize;
    loop {
        if p + 4 > data.len() {
            return None;
        }
        let last = (data[p] & 0x80) != 0;
        let btype = data[p] & 0x7f;
        let len =
            ((data[p + 1] as usize) << 16) | ((data[p + 2] as usize) << 8) | (data[p + 3] as usize);
        p += 4;
        if p + len > data.len() {
            return None;
        }
        if btype == 4 {
            if let Some(text) = vorbis_lyrics(&data[p..p + len]) {
                return Some(text);
            }
        }
        if last {
            return None;
        }
        p += len;
    }
}

/// Vorbis comment 块里找歌词：块结构 = 小端长度 + UTF-8 字符串。
fn vorbis_lyrics(b: &[u8]) -> Option<String> {
    let mut p = 0usize;
    let rd32 = |b: &[u8], p: &mut usize| -> Option<u32> {
        if *p + 4 > b.len() {
            return None;
        }
        let v = u32::from_le_bytes([b[*p], b[*p + 1], b[*p + 2], b[*p + 3]]);
        *p += 4;
        Some(v)
    };
    let rdstr = |b: &[u8], p: &mut usize| -> Option<String> {
        let n = rd32(b, p)? as usize;
        if *p + n > b.len() {
            return None;
        }
        let s = String::from_utf8_lossy(&b[*p..*p + n]).to_string();
        *p += n;
        Some(s)
    };
    let _vendor = rdstr(b, &mut p);
    let count = rd32(b, &mut p)?;
    for _ in 0..count {
        let item = rdstr(b, &mut p)?;
        let (k, v) = item.split_once('=')?;
        // ⚠️ 键名大小写不统一（实测有 `LYRICS=` 也有 `UnsyncedLyrics=`）
        match k.to_ascii_uppercase().as_str() {
            "LYRICS" | "UNSYNCEDLYRICS" | "UNSYNCED LYRICS" => {
                let text = v.trim();
                if !text.is_empty() {
                    return Some(text.to_string());
                }
            }
            _ => {}
        }
    }
    None
}

/// MP3：在 ID3v2 里找 `USLT` 帧。
///
/// 帧体布局：`编码(1) 语言(3) 描述(以 \0 结尾，编码决定单/双字节) 歌词正文`
/// —— 和 `APIC` 的描述串一样，所以跳过逻辑直接复用同一套判断。
fn mp3_lyrics(data: &[u8]) -> Option<String> {
    if data.len() < 10 || &data[0..3] != b"ID3" {
        return None;
    }
    let version = data[3];
    let tag_size = ((data[6] as usize & 0x7f) << 21)
        | ((data[7] as usize & 0x7f) << 14)
        | ((data[8] as usize & 0x7f) << 7)
        | (data[9] as usize & 0x7f);
    let end = (10 + tag_size).min(data.len());
    let tag = &data[10..end];

    let mut p = 0usize;
    while p + 10 <= tag.len() {
        let id = &tag[p..p + 4];
        if id == [0, 0, 0, 0] {
            break;
        }
        let size = id3_frame_size(
            version,
            [tag[p + 4], tag[p + 5], tag[p + 6], tag[p + 7]],
            tag.len() - p - 10,
        );
        if p + 10 + size > tag.len() {
            break;
        }
        if id == b"USLT" {
            let body = &tag[p + 10..p + 10 + size];
            if let Some(text) = uslt_text(body) {
                return Some(text);
            }
        }
        // `SYLT`（同步歌词）**故意不处理**：它是 (时间戳 + 文本) 的二进制序列，
        // 解码规则多且实测素材里一个都没有。真遇到了再加，不要凭猜实现。
        p += 10 + size;
    }
    None
}

/// `USLT` 帧体 → 歌词文本。
fn uslt_text(b: &[u8]) -> Option<String> {
    if b.len() < 5 {
        return None;
    }
    let enc = b[0];
    let mut p = 4usize; // 编码(1) + 语言码(3)
    if enc == 1 || enc == 2 {
        // UTF-16：描述以双字节 \0\0 结尾
        loop {
            if p + 2 > b.len() {
                return None;
            }
            if b[p] == 0 && b[p + 1] == 0 {
                p += 2;
                break;
            }
            p += 2;
        }
    } else {
        let end = b[p..].iter().position(|&c| c == 0)? + p;
        p = end + 1;
    }
    if p >= b.len() {
        return None;
    }
    // 复用 `decode_id3_text`：把编码字节拼回去就能按同一套规则解码
    let mut buf = Vec::with_capacity(b.len() - p + 1);
    buf.push(enc);
    buf.extend_from_slice(&b[p..]);
    let text = decode_id3_text(&buf)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// 从 MIME 推封面扩展名。认不出时按 JPEG（绝大多数内嵌封面都是 JPEG）。
pub fn cover_extension(mime: &str) -> &'static str {
    let m = mime.to_ascii_lowercase();
    if m.contains("png") {
        "png"
    } else if m.contains("webp") {
        "webp"
    } else if m.contains("gif") {
        "gif"
    } else if m.contains("bmp") {
        "bmp"
    } else {
        "jpg"
    }
}

/// 音频封面的存放目录名（**独立目录，与漫画的 `covers/` 分开**）。
///
/// 为什么单开：`covers/<id>/` 是按 `works.id` 命名的，而音频在**另外两张表**
/// 里也有自己的 id —— 两套自增序列会撞号（漫画的 5 号与音频的 5 号落进同一个
/// 目录）。仓库里已有 `novel_covers/` / `remote_covers/` 的先例，跟着走。
pub const AUDIO_COVER_DIR: &str = "audio_covers";

/// 把封面字节写成文件，返回**相对 `app_data` 的路径**（如 `audio_covers/12/cover.jpg`）。
///
/// 返回相对路径是刻意的：手机上 `app_data` 的绝对路径与桌面不同，
/// 库里存的必须是"相对于 app_data"的路径，两端才能各自解析。
/// 取绝对路径用 [`resolve_cover_path`]。
pub fn export_cover_to_dir(
    app_data: &Path,
    audio_work_id: i64,
    bytes: &[u8],
    mime: &str,
) -> Result<String, String> {
    let dir = app_data.join(AUDIO_COVER_DIR).join(audio_work_id.to_string());
    std::fs::create_dir_all(&dir).map_err(|e| format!("建封面目录失败：{e}"))?;
    let name = format!("cover.{}", cover_extension(mime));
    let full = dir.join(&name);
    std::fs::write(&full, bytes).map_err(|e| format!("写封面失败：{e}"))?;
    Ok(format!("{AUDIO_COVER_DIR}/{audio_work_id}/{name}"))
}

/// 把库里存的相对封面路径还原成绝对路径。
///
/// 兼容两种历史值：相对路径（新）与绝对路径（万一有人手工塞过）。
/// 文件不存在时返回 `None`，调用方回退到生成式封面。
pub fn resolve_cover_path(app_data: &Path, stored: &str) -> Option<std::path::PathBuf> {
    let trimmed = stored.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = {
        let p = std::path::Path::new(trimmed);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            app_data.join(p)
        }
    };
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

/// 把封面字节缩成一张小图，返回可直接放进 `<img src>` 的数据 URL。
///
/// 边长 160px 是量出来的：列表格子约 90–130px（1080 宽 4 列），
/// 2 倍屏下 160–260px 就够；取 160 能让单张 base64 控制在 8–15KB，
/// 一屏几十格也不过几百 KB。
///
/// **失败返回 `None`**（不是 Err）：缩略图只是显示优化，
/// 原图还在磁盘上，缺了它不该影响导入。
pub fn cover_data_url(bytes: &[u8], edge: u32) -> Option<String> {
    let img = image::load_from_memory(bytes).ok()?;
    let thumb = img.thumbnail(edge, edge);
    let mut out = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 78);
    thumb.to_rgb8().write_with_encoder(encoder).ok()?;
    Some(format!(
        "data:image/jpeg;base64,{}",
        base64_encode(&out)
    ))
}

/// 最小 base64 编码（不引依赖：wenman-core 里已经有 base64 crate，
/// 这里直接用它，避免两套实现）。
fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

// ============================================================================
// 递归扫描
// ============================================================================

/// 递归扫描目录下所有音频文件。返回 `(成功列表, 失败数)`。
pub fn scan_dir(root: &Path) -> (Vec<AudioMeta>, usize) {
    let mut out = Vec::new();
    let mut errors = 0usize;
    walk(root, &mut out, &mut errors);
    (out, errors)
}

fn walk(dir: &Path, out: &mut Vec<AudioMeta>, errors: &mut usize) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out, errors);
        } else if is_audio_path(&p) {
            match probe(&p) {
                Ok(m) => out.push(m),
                Err(_) => *errors += 1,
            }
        }
    }
}

// ============================================================================
// 测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// `"3/12"` 拆解
    #[test]
    fn split_num_works() {
        assert_eq!(split_num("3/12"), (Some(3), Some(12)));
        assert_eq!(split_num("7"), (Some(7), None));
        assert_eq!(split_num(" 5 / 9 "), (Some(5), Some(9)));
        assert_eq!(split_num("abc"), (None, None));
    }

    /// 年份从多种写法里取
    #[test]
    fn parse_year_works() {
        assert_eq!(parse_year("2024"), Some(2024));
        assert_eq!(parse_year("2024-05-01"), Some(2024));
        assert_eq!(parse_year("2024/05"), Some(2024));
        assert_eq!(parse_year("24"), None, "两位年份不接受");
        assert_eq!(parse_year("9999"), None, "超出合理范围");
    }

    /// ⭐ 回归：`STREAMINFO` 位打包必须取**连续 8 字节**（第 10–17）。
    /// 只取 6 字节会整体右移，表现为 0Hz / 13bit / 6ch 这种荒谬值。
    #[test]
    fn streaminfo_bit_packing() {
        let mut body = vec![0u8; 34];
        // 造一个 44100Hz / 2ch / 16bit / 237.3s 的 STREAMINFO
        let sample_rate: u64 = 44_100;
        let channels_minus_1: u64 = 1;
        let bits_minus_1: u64 = 15;
        let total_samples: u64 = (237.3 * 44_100.0) as u64;
        let v = (sample_rate << 44)
            | (channels_minus_1 << 41)
            | (bits_minus_1 << 36)
            | total_samples;
        body[10..18].copy_from_slice(&v.to_be_bytes());

        let mut m = AudioMeta::default();
        parse_streaminfo(&body, &mut m);

        assert_eq!(m.sample_rate, Some(44_100), "采样率");
        assert_eq!(m.channels, Some(2), "声道数");
        assert_eq!(m.bit_depth, Some(16), "位深");
        let d = m.duration_secs.expect("时长");
        assert!((d - 237.3).abs() < 0.5, "时长应约 237.3s，实际 {d}");
    }

    /// Hi-Res 判定：>48kHz 或 >16bit
    #[test]
    fn hires_detection() {
        let mut m = AudioMeta::default();
        assert!(!m.is_hires(), "空元数据不算 Hi-Res");

        m.sample_rate = Some(44_100);
        m.bit_depth = Some(16);
        assert!(!m.is_hires(), "44.1kHz/16bit 是 CD 规格，不算 Hi-Res");

        m.sample_rate = Some(96_000);
        assert!(m.is_hires(), "96kHz 算 Hi-Res");

        m.sample_rate = Some(44_100);
        m.bit_depth = Some(24);
        assert!(m.is_hires(), "24bit 算 Hi-Res");
    }

    /// 技术信息行的格式
    #[test]
    fn tech_line_format() {
        let m = AudioMeta {
            format: "FLAC".into(),
            sample_rate: Some(44_100),
            bit_depth: Some(16),
            channels: Some(2),
            bitrate_kbps: Some(836),
            ..Default::default()
        };
        assert_eq!(m.tech_line(), "FLAC · 44100 Hz · 16 bit · 2ch · 836 kbps");
    }

    /// 扩展名判定
    #[test]
    fn audio_ext_detection() {
        assert!(is_audio_path(Path::new("a.flac")));
        assert!(is_audio_path(Path::new("a.FLAC")), "大小写不敏感");
        assert!(is_audio_path(Path::new("a.mp3")));
        assert!(is_audio_path(Path::new("a.wav")));
        assert!(!is_audio_path(Path::new("a.qrc")), "歌词文件不是音频");
        assert!(!is_audio_path(Path::new("a.cbz")));
        assert!(!is_audio_path(Path::new("noext")));
    }

    /// Vorbis comment 解析（含常见键名变体）
    #[test]
    fn vorbis_comment_parsing() {
        let mut body = Vec::new();
        let vendor = b"test";
        body.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        body.extend_from_slice(vendor);
        // 5 条注释
        let items: Vec<&[u8]> = vec![
            b"TITLE=\xe5\x81\x87\xe8\xa1\x8c\xe5\x83\xa7",
            b"ARTIST=\xe5\xb4\x94\xe5\x81\xa5",
            b"ALBUM=test album",
            b"TRACKNUMBER=3/12",
            b"DATE=2024-05-01",
        ];
        body.extend_from_slice(&(items.len() as u32).to_le_bytes());
        for it in items {
            body.extend_from_slice(&(it.len() as u32).to_le_bytes());
            body.extend_from_slice(it);
        }

        let mut m = AudioMeta::default();
        parse_vorbis_comment(&body, &mut m);

        assert_eq!(m.title.as_deref(), Some("假行僧"));
        assert_eq!(m.artist.as_deref(), Some("崔健"));
        assert_eq!(m.album.as_deref(), Some("test album"));
        assert_eq!(m.track_no, Some(3));
        assert_eq!(m.track_total, Some(12));
        assert_eq!(m.year, Some(2024));
    }

    /// 封面取出：**这个文件有没有内嵌图，得真拿到字节才算数**。
    ///
    /// 之前解析器只有 `cover_bytes: Option<usize>`（长度），所以界面上画不出封面。
    /// 这条测试拿真实素材验证（`E:\音频\慢` 实测 195/207 有内嵌封面）。
    /// 找不到素材就跳过而不是假装通过 —— 但**不许**把"没素材"当成"通过"。
    #[test]
    fn extracts_embedded_cover_from_real_file_if_available() {
        let dir = std::path::Path::new(r"E:\音频\慢");
        if !dir.is_dir() {
            eprintln!("跳过：没有真实素材目录 {}", dir.display());
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut checked = 0usize;
        let mut with_cover = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_audio_path(&path) {
                continue;
            }
            let Ok(meta) = probe(&path) else { continue };
            let Ok(bytes) = cover_bytes(&path) else { continue };
            match (meta.cover_bytes, bytes) {
                // 解析器说有封面 → 必须真取出字节，而且大小要对得上
                (Some(reported), Some(actual)) => {
                    assert_eq!(
                        actual.len(),
                        reported,
                        "{}：解析器报告封面 {reported} 字节，实际取出 {} 字节",
                        path.display(),
                        actual.len()
                    );
                    assert!(actual.len() > 100, "封面太小，八成切错了");
                    with_cover += 1;
                }
                // 解析器说没有 → 就该是 None，不能凭空造出字节
                (None, None) => {}
                (Some(reported), None) => panic!(
                    "{}：报告有 {reported} 字节封面，却没取出来",
                    path.display()
                ),
                (None, Some(actual)) => panic!(
                    "{}：报告没有封面，却取出了 {} 字节",
                    path.display(),
                    actual.len()
                ),
            }
            checked += 1;
            if checked >= 40 {
                break;
            }
        }
        eprintln!("真实素材抽查：{checked} 个文件，{with_cover} 个取出封面");
        assert!(checked > 0, "素材目录里一个音频都没扫到，测试等于没跑");
    }

    /// 取不到封面不能算失败（很多文件本来就没有），但坏文件要报错。
    #[test]
    fn missing_cover_is_none_not_error() {
        // 不存在的文件 → 报错（这是真失败）
        assert!(cover_bytes(std::path::Path::new("nope.flac")).is_err());
        // 不认识的扩展名 → Ok(None)，不是错误
        assert_eq!(cover_bytes(std::path::Path::new("a.ogg")).ok(), Some(None));
        // 假的 FLAC 内容 → 报"不是 FLAC"
        let temp = std::env::temp_dir().join("wenman-cover-fake.flac");
        let _ = std::fs::write(&temp, b"not a flac at all");
        assert!(cover_bytes(&temp).is_err());
        let _ = std::fs::remove_file(&temp);
    }

    /// 扩展名映射（UI 存盘时用）
    #[test]
    fn cover_extension_mapping() {
        assert_eq!(cover_extension("image/jpeg"), "jpg");
        assert_eq!(cover_extension("image/png"), "png");
        assert_eq!(cover_extension("IMAGE/PNG"), "png", "大小写不敏感");
        assert_eq!(cover_extension("image/webp"), "webp");
        assert_eq!(cover_extension(""), "jpg", "认不出按 JPEG");
    }

    /// ⭐⭐ ID3v2.3 与 v2.4 的帧长编码**不一样**，而这个区别会让解析器跳错位置。
    ///
    /// 真事故（`E:\音频\慢\无地自容 - 黑豹乐队.mp3`，ID3v2.3）：
    /// `USLT` 帧真实长度 **2702**，按 synchsafe 解出来是 **1294**。
    /// 我为了"兼容两种"写成"synchsafe 放得下就用 synchsafe"，于是：
    /// 跳 1294 → 落进 USLT 正文 → 当成帧头 → **后面真正的 APIC 被跳过**，
    /// 表现为"这文件明明有封面却报告没有"。
    ///
    /// 这条测试**必须两种版本都造**：只手写一种字节布局，恰好能对上错的那条路，
    /// 测试会绿着骗人 —— 我第一版就差点这么写。
    #[test]
    fn id3_frame_size_respects_version() {
        // 2702 = 0x00000A8E。v2.3 是**普通大端**四个字节。
        let plain = [0x00, 0x00, 0x0A, 0x8E];
        // 同一个 2702 在 v2.4 里是 **synchsafe**：每字节只用低 7 位
        //   2702 = 0b10_1000_1110 → 三段 7 位：0b0010101=0x15, 0b0001110=0x0E
        // ⚠️ 这个字面量我第一版手算错了（写成 0x14,0x2E），测试立刻红了 ——
        // 正好说明"手算字节"不能凭感觉，要么用工具算，要么让测试来验。
        let synchsafe = [0x00, 0x00, 0x15, 0x0E];

        assert_eq!(id3_frame_size(3, plain, 100_000), 2702, "v2.3 必须按普通大端读");
        assert_eq!(id3_frame_size(4, synchsafe, 100_000), 2702, "v2.4 必须按 synchsafe 读");

        // 关键：**不能拿 v2.3 的字节按 synchsafe 解释**。那正是当初的 bug ——
        // 同一个字节序列，按 synchsafe 读出来是 1294，于是跳错位置、跳过 APIC。
        assert_eq!(
            id3_frame_size(4, plain, 100_000),
            1294,
            "这正是当初算错的那个值（1294 而不是 2702）"
        );

        // 版本未知时退化成"哪个放得下用哪个"，但绝不能超出剩余空间
        assert_eq!(id3_frame_size(0, plain, 100_000), 2702);
        assert_eq!(id3_frame_size(0, plain, 100), 1294, "plain 放不下才退 synchsafe");
    }

    /// 真实素材上的回归：有内嵌封面的文件，`probe` 与 `cover_bytes` 必须一致。
    ///
    /// 这条守在真实文件上（合成数据测不出 v2.3/v2.4 的混淆）。
    #[test]
    fn probe_and_cover_bytes_agree_on_real_mp3() {
        let dir = std::path::Path::new(r"E:\音频\慢");
        if !dir.is_dir() {
            eprintln!("跳过：没有真实素材目录");
            return;
        }
        let mut checked = 0usize;
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("mp3"))
                    != Some(true)
                {
                    continue;
                }
                let Ok(meta) = probe(&path) else { continue };
                let bytes = cover_bytes(&path).expect("读取封面不该报错");
                if let Some(reported) = meta.cover_bytes {
                    let actual = bytes.unwrap_or_else(|| {
                        panic!(
                            "{}：probe 报告有 {reported} 字节封面，cover_bytes 却没取出来",
                            path.display()
                        )
                    });
                    assert_eq!(actual.len(), reported, "{}", path.display());
                }
                checked += 1;
            }
        }
        assert!(checked > 0, "素材目录里没有 MP3，测试等于没跑");
        eprintln!("真实 MP3 抽查：{checked} 个");
    }

    /// AIFF 那种大端/小端混用不该崩；截断数据要安全返回而不是 panic
    #[test]
    fn truncated_input_does_not_panic() {
        let mut m = AudioMeta::default();
        parse_streaminfo(&[0u8; 5], &mut m); // 太短
        parse_vorbis_comment(&[0xFF], &mut m); // 垃圾
        parse_flac_picture(&[1, 2], &mut m);
        parse_apic(&[]);
        assert_eq!(m.sample_rate, None, "垃圾输入不应产生元数据");
    }

    /// 造一个 `fmt ` + `data` + `id3 ` 的 WAV（字节布局照抄真机夹具
    /// `梁博-苦与乐.wav` 的实测形态：ID3 块吊在 `data` **后面**，块名小写）。
    fn build_wav_with_id3(frames: &[u8], with_id3: bool) -> Vec<u8> {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&0u32.to_le_bytes()); // 大小回头补
        wav.extend_from_slice(b"WAVE");

        // fmt ：PCM / 2ch / 44100Hz / 16bit
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&1u16.to_le_bytes()); // PCM
        fmt.extend_from_slice(&2u16.to_le_bytes()); // 声道
        fmt.extend_from_slice(&44_100u32.to_le_bytes());
        fmt.extend_from_slice(&176_400u32.to_le_bytes()); // 字节率
        fmt.extend_from_slice(&4u16.to_le_bytes()); // 块对齐
        fmt.extend_from_slice(&16u16.to_le_bytes()); // 位深
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        wav.extend_from_slice(&fmt);

        // data：8 字节静音
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&8u32.to_le_bytes());
        wav.extend_from_slice(&[0u8; 8]);

        if with_id3 {
            // 一整个 ID3v2.3 标签（头 10 字节 + 帧），和 MP3 里那份同构
            let mut tag = Vec::new();
            tag.extend_from_slice(b"ID3");
            tag.extend_from_slice(&[0x03, 0x00, 0x00]); // v2.3 / 无 flags
            let size_at = tag.len();
            tag.extend_from_slice(&[0, 0, 0, 0]); // synchsafe 长度回头补
            tag.extend_from_slice(frames);
            let n = (tag.len() - 10) as u32;
            tag[size_at] = ((n >> 21) & 0x7F) as u8;
            tag[size_at + 1] = ((n >> 14) & 0x7F) as u8;
            tag[size_at + 2] = ((n >> 7) & 0x7F) as u8;
            tag[size_at + 3] = (n & 0x7F) as u8;

            wav.extend_from_slice(b"id3 ");
            wav.extend_from_slice(&(tag.len() as u32).to_le_bytes());
            wav.extend_from_slice(&tag);
            if tag.len() % 2 == 1 {
                wav.push(0); // RIFF 偶数字节对齐
            }
        }

        let riff_len = (wav.len() - 8) as u32;
        wav[4..8].copy_from_slice(&riff_len.to_le_bytes());
        wav
    }

    /// 一个 ID3v2.3 文本帧：帧头 10 字节（id + **普通大端**长度 + flags）+ `0x01` + UTF-16LE BOM
    fn id3_text_frame(id: &[u8; 4], text: &str) -> Vec<u8> {
        let mut body = vec![0x01u8]; // 编码：UTF-16 带 BOM
        body.extend_from_slice(&[0xFF, 0xFE]); // BOM
        for unit in text.encode_utf16() {
            body.extend_from_slice(&unit.to_le_bytes());
        }
        let mut f = Vec::new();
        f.extend_from_slice(id);
        f.extend_from_slice(&(body.len() as u32).to_be_bytes()); // v2.3 = 普通大端
        f.extend_from_slice(&[0u8, 0u8]); // flags
        f.extend_from_slice(&body);
        f
    }

    /// ⭐ WAV 里 `id3 ` 块必须被读出来（真机夹具上丢过 TIT2/TPE1）。
    ///
    /// 症状：界面拿**文件名**当曲名（「梁博-苦与乐」），艺术家空 ——
    /// 而文件里写着「苦与乐」/「梁博」。原因是 `parse_wav` 只认 `fmt `/`data`，
    /// 其余块一律跳过。
    #[test]
    fn wav_id3_chunk_is_read() {
        let mut frames = Vec::new();
        frames.extend_from_slice(&id3_text_frame(b"TIT2", "苦与乐"));
        frames.extend_from_slice(&id3_text_frame(b"TPE1", "梁博"));
        frames.extend_from_slice(&id3_text_frame(b"TALB", "真机夹具专辑"));

        let p = std::env::temp_dir().join("wenman-wav-id3-test.wav");
        let _ = std::fs::write(&p, build_wav_with_id3(&frames, true));
        let m = probe(&p).expect("带 id3 块的 WAV 必须能解析");
        assert_eq!(m.format, "WAV");
        assert_eq!(m.title.as_deref(), Some("苦与乐"), "TIT2 没读出来");
        assert_eq!(m.artist.as_deref(), Some("梁博"), "TPE1 没读出来");
        assert_eq!(m.album.as_deref(), Some("真机夹具专辑"));
        // 技术信息不能因为多读一个块就丢
        assert_eq!(m.sample_rate, Some(44_100));
        assert_eq!(m.channels, Some(2));
        assert_eq!(m.bit_depth, Some(16));
        let _ = std::fs::remove_file(&p);

        // 反例：没有 id3 块的 WAV **不许**凭空造出标签（宁可为空）
        let q = std::env::temp_dir().join("wenman-wav-no-id3-test.wav");
        let _ = std::fs::write(&q, build_wav_with_id3(&[], false));
        let n = probe(&q).expect("普通 WAV 必须能解析");
        assert_eq!(n.title, None);
        assert_eq!(n.artist, None);
        let _ = std::fs::remove_file(&q);
    }

    /// 真实素材回归：夹具里那个 WAV 的 TIT2/TPE1 现在必须读得出来。
    /// 素材不在就跳过（不假装通过）—— 但真机夹具用的就是它，别删。
    #[test]
    fn real_wav_fixture_tags_are_read_if_available() {
        let p = std::path::Path::new(r"E:\音频\慢\梁博-苦与乐.wav");
        if !p.is_file() {
            eprintln!("跳过：没有 {}", p.display());
            return;
        }
        let m = probe(p).expect("夹具 WAV 必须能解析");
        assert_eq!(m.title.as_deref(), Some("苦与乐"), "TIT2 没读出来");
        assert_eq!(m.artist.as_deref(), Some("梁博"), "TPE1 没读出来");
        assert_eq!(m.format, "WAV");
        assert!(m.duration_secs.unwrap_or(0.0) > 400.0);
    }

    // ========================================================================
    // ID3v1（尾块）—— 回退读，ID3v2 永远优先
    // ========================================================================

    /// 造一个 128 字节的 ID3v1.1 尾块。
    fn build_id3v1(
        title: &str,
        artist: &str,
        album: &str,
        year: &str,
        track: u8,
        genre: u8,
    ) -> [u8; 128] {
        let mut tail = [0u8; 128];
        tail[0..3].copy_from_slice(b"TAG");
        let put = |dst: &mut [u8], value: &str| {
            let b = value.as_bytes();
            let n = b.len().min(dst.len());
            dst[..n].copy_from_slice(&b[..n]);
        };
        put(&mut tail[3..33], title);
        put(&mut tail[33..63], artist);
        put(&mut tail[63..93], album);
        put(&mut tail[93..97], year);
        // ID3v1.1：comment 的第 28 字节（tail[125]）为 0 ⇒ track 有效
        tail[125] = 0;
        tail[126] = track;
        tail[127] = genre;
        tail
    }

    /// ⭐ 流派索引表：**官方 0..79 + Winamp 扩展 80..147**，边界逐条钉住。
    #[test]
    fn id3v1_genre_table_covers_the_documented_range() {
        assert_eq!(id3v1_genre_name(0), Some("Blues"), "0 必须是 Blues（真机那个文件）");
        assert_eq!(id3v1_genre_name(17), Some("Rock"));
        assert_eq!(id3v1_genre_name(79), Some("Hard Rock"), "官方表最后一条是 79");
        assert_eq!(id3v1_genre_name(80), Some("Folk"), "80 起是 Winamp 扩展");
        assert_eq!(id3v1_genre_name(147), Some("Synthpop"), "扩展表最后一条是 147");
        // ⚠️ 148..=254 我没有可信对照表 → 必须**不给名字**，而不是编一个
        assert_eq!(id3v1_genre_name(148), None);
        assert_eq!(id3v1_genre_name(200), None);
        assert_eq!(id3v1_genre_name(254), None);
        // 255 是「没有流派」，不是第 255 号流派
        assert_eq!(id3v1_genre_name(255), None);
        assert_eq!(ID3V1_GENRES.len(), 148, "表长 = 0..147 共 148 条");
    }

    /// ⭐ ID3v1 尾块要读出 title/artist/album/year/track/genre。
    #[test]
    fn id3v1_tail_is_parsed() {
        let tail = build_id3v1("无地自容", "黑豹乐队", "黑豹1", "1991", 7, 0);
        let mut m = AudioMeta::default();
        parse_id3v1(&tail, &mut m);
        assert_eq!(m.title.as_deref(), Some("无地自容"));
        assert_eq!(m.artist.as_deref(), Some("黑豹乐队"));
        assert_eq!(m.album.as_deref(), Some("黑豹1"));
        assert_eq!(m.year, Some(1991));
        assert_eq!(m.track_no, Some(7));
        assert_eq!(m.genre.as_deref(), Some("Blues"), "索引 0 → Blues");

        // 反例 1：不是 TAG 头 → 一个字段都不许动
        let junk = [0u8; 128];
        let mut n = AudioMeta::default();
        parse_id3v1(&junk, &mut n);
        assert_eq!(n.title, None);
        assert_eq!(n.genre, None);

        // 反例 2：genre = 255（没有流派）→ 不许凭空给一个
        let mut t2 = build_id3v1("x", "y", "z", "", 0, 255);
        t2[126] = 0; // track = 0 = 无
        let mut p = AudioMeta::default();
        parse_id3v1(&t2, &mut p);
        assert_eq!(p.genre, None, "255 是「没有流派」，不是某个流派");
        assert_eq!(p.track_no, None, "track = 0 表示没有");
        assert_eq!(p.year, None, "年份为空时不许编");

        // 反例 3：坏年份（不是 4 位数字）→ 拒绝
        let t3 = build_id3v1("x", "y", "z", "Cool", 1, 17);
        let mut q = AudioMeta::default();
        parse_id3v1(&t3, &mut q);
        assert_eq!(q.year, None, "坏年份必须被拒绝（与 parse_year 同一口径）");
        assert_eq!(q.genre.as_deref(), Some("Rock"));
    }

    /// ⭐⭐ **ID3v2 永远优先**：两个块都有时，尾块不许覆盖正经标签。
    ///
    /// 真机形态就是"两个块都有"（实测 `郝云 - 活着 [mqms2].mp3` = ID3v2.3 + ID3v1.1），
    /// 而 ID3v1 是**退化**的（latin-1 单字节、流派只有索引、没有专辑艺术家/碟号）。
    #[test]
    fn id3v2_wins_over_id3v1() {
        let tail = build_id3v1("尾块标题", "尾块艺术家", "尾块专辑", "1999", 9, 17);
        // 模拟"ID3v2 已经读到一部分字段"的状态
        let mut m = AudioMeta {
            title: Some("正经标题".into()),
            artist: Some("正经艺术家".into()),
            ..AudioMeta::default()
        };
        parse_id3v1(&tail, &mut m);
        assert_eq!(m.title.as_deref(), Some("正经标题"), "尾块不许覆盖 TIT2");
        assert_eq!(m.artist.as_deref(), Some("正经艺术家"), "尾块不许覆盖 TPE1");
        // ID3v2 没给的字段，尾块来补 —— 这正是回退该干的事
        assert_eq!(m.album.as_deref(), Some("尾块专辑"), "TALB 缺失时由尾块补");
        assert_eq!(m.year, Some(1999), "TYER 缺失时由尾块补");
        assert_eq!(m.track_no, Some(9));
        assert_eq!(m.genre.as_deref(), Some("Rock"));
    }

    /// ⭐ 端到端：**只有 ID3v1** 的 mp3（ID3v2 里没有 TCON）必须读得出流派。
    ///
    /// 真机夹具 `无地自容 - 黑豹乐队.mp3` 就是这一档：`TCON` 三个字节在 ID3v2 区里
    /// 根本不存在，而尾块 genre = 0 = Blues。修前库里流派是空的。
    #[test]
    fn mp3_with_only_id3v1_genre_reads_blues() {
        // 一个最小的 MP3：ID3v2 只写 TIT2/TPE1（**没有 TCON**）+ 一帧 MPEG 头 + ID3v1 尾块
        let mut frames = Vec::new();
        frames.extend_from_slice(&id3_text_frame(b"TIT2", "无地自容"));
        frames.extend_from_slice(&id3_text_frame(b"TPE1", "黑豹乐队"));
        let mut buf = Vec::new();
        buf.extend_from_slice(b"ID3");
        buf.extend_from_slice(&[0x03, 0x00, 0x00]);
        let n = frames.len() as u32;
        buf.extend_from_slice(&[
            ((n >> 21) & 0x7F) as u8,
            ((n >> 14) & 0x7F) as u8,
            ((n >> 7) & 0x7F) as u8,
            (n & 0x7F) as u8,
        ]);
        buf.extend_from_slice(&frames);
        // 一个合法的 MPEG-1 Layer III 帧头（0xFFFB9000 那类），让采样率/位率解析也得跑
        buf.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        buf.extend_from_slice(&[0u8; 512]);
        // 尾块：流派 0 = Blues，其它字段留空（走"ID3v2 已经给了"那条路）
        buf.extend_from_slice(&build_id3v1("", "", "", "", 0, 0));

        let p = std::env::temp_dir().join("wenman-id3v1-only.mp3");
        let _ = std::fs::write(&p, &buf);
        let m = probe(&p).expect("这个 mp3 必须能解析");
        assert_eq!(m.format, "MP3");
        assert_eq!(m.title.as_deref(), Some("无地自容"), "TIT2（ID3v2）");
        assert_eq!(m.artist.as_deref(), Some("黑豹乐队"), "TPE1（ID3v2）");
        assert_eq!(
            m.genre.as_deref(),
            Some("Blues"),
            "TCON 缺失 ⇒ 必须回退读尾块的 genre 索引（0 = Blues）"
        );
        let _ = std::fs::remove_file(&p);

        // 反例：没有尾块时，流派仍然是空（回退不许凭空造）
        buf.truncate(buf.len() - 128);
        let q = std::env::temp_dir().join("wenman-id3v1-none.mp3");
        let _ = std::fs::write(&q, &buf);
        let n2 = probe(&q).expect("必须能解析");
        assert_eq!(n2.genre, None, "没有尾块就不该有流派");
        let _ = std::fs::remove_file(&q);
    }

    /// 真实素材回归：夹具里那个 ID3v1-only 的流派必须读出来。
    /// 素材不在就跳过（不假装通过）。
    #[test]
    fn real_id3v1_only_genre_is_read_if_available() {
        let p = std::path::Path::new(r"E:\音频\慢\无地自容 - 黑豹乐队.mp3");
        if !p.is_file() {
            eprintln!("跳过：没有 {}", p.display());
            return;
        }
        let m = probe(p).expect("夹具 mp3 必须能解析");
        assert_eq!(m.title.as_deref(), Some("无地自容"));
        assert_eq!(m.artist.as_deref(), Some("黑豹乐队"));
        assert_eq!(
            m.genre.as_deref(),
            Some("Blues"),
            "这个文件的流派只在 ID3v1 尾块里（TCON 不存在），必须读出来"
        );
    }
}
