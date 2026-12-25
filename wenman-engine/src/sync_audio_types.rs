//! 音频桥接共享 DTO（从桌面 telegram.rs 的 SyncAudioTrack 抽取，供 iOS 引擎使用）。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncAudioTrack {
    #[serde(default)]
    pub uid: Option<String>,
    #[serde(default)]
    pub song_key: Option<String>,
    #[serde(default)]
    pub source_preferred: bool,
    #[serde(default)]
    pub format: Option<String>,
    pub file_name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub disc_no: Option<i64>,
    #[serde(default)]
    pub track_no: Option<i64>,
    #[serde(default)]
    pub duration_secs: Option<f64>,
    #[serde(default)]
    pub sample_rate: Option<i64>,
    #[serde(default)]
    pub bit_depth: Option<i64>,
    #[serde(default)]
    pub channels: Option<i64>,
    #[serde(default)]
    pub bitrate_kbps: Option<i64>,
    #[serde(default)]
    pub file_size: i64,
    #[serde(default)]
    pub remote_channel_id: Option<i64>,
    #[serde(default)]
    pub remote_message_id: Option<i64>,
    #[serde(default)]
    pub lyrics: Option<String>,
    #[serde(default)]
    pub content_hash: Option<String>,
}
