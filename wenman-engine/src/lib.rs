//! 文漫平台无关服务核心（Phase 0B 最小骨架）。
//!
//! 这里刻意不依赖 Tauri、Windows、Android 或 Swift 类型。
//! 当前只提供版本和问候字符串，用于验证 Rust → C ABI → Swift 的链路；
//! 后续再逐步迁入 Telegram、同步、SQLite 等真正的平台无关服务。

#![forbid(unsafe_code)]

mod proxy;
mod session;
mod ai;
pub mod telegram;
mod sync_audio_types;
mod sync_v5;
mod sync_v5_ai;
mod sync_v5_ai_compat;
mod sync_v5_audio;
mod sync_v5_audio_local;
mod sync_v5_library;
mod sync_v5_read;
mod sync_v5_video;
mod sync_v5_video_local;

pub const ENGINE_NAME: &str = "wenman-engine";
pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineInfo {
    pub name: &'static str,
    pub version: &'static str,
}

pub fn engine_info() -> EngineInfo {
    EngineInfo {
        name: ENGINE_NAME,
        version: ENGINE_VERSION,
    }
}

pub fn version_string() -> String {
    format!("{ENGINE_NAME} {ENGINE_VERSION}")
}

pub fn greet(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() {
        "你好，文漫！来自 Rust 引擎".to_string()
    } else {
        format!("你好，{name}！来自 Rust 引擎")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_info_has_expected_name_and_version() {
        let info = engine_info();
        assert_eq!(info.name, "wenman-engine");
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(
            version_string(),
            format!("wenman-engine {}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn greet_includes_name() {
        assert_eq!(greet("文漫 iOS"), "你好，文漫 iOS！来自 Rust 引擎");
    }

    #[test]
    fn greet_falls_back_for_blank_name() {
        assert_eq!(greet("   "), "你好，文漫！来自 Rust 引擎");
    }
}
