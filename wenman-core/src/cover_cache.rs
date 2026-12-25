//! 阶段 14D：远端封面的**内容寻址缓存**。
//!
//! v4 的封面真相是 `sync_video.cover_msg + cover_sha`；B 端本地没有这个 sha 的
//! 图片时，按 `cover_msg` 从「文漫·视频信息」把图取回来，**先校验 sha256 再落盘**。
//!
//! 缓存文件名就是 sha（`video-covers/remote/<sha>.<jpg|png|webp>`）：
//! - 同一张封面在多台视频/多次打开之间只存一份；
//! - 换封面后旧 sha 文件不会被新 key 引用，不会“复活”；
//! - 下载失败/哈希不符时**绝不写文件**，UI 继续显示占位图。
//!
//! 本模块只做纯本地文件/哈希，不联网、不读 DB —— 网络下载在 tauri 层，
//! 这样哈希校验与“不写错图”可以被单测直接钉住。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// 远端封面在 `app_data` 下的子目录。
pub const COVER_CACHE_SUBDIR: &str = "video-covers/remote";
/// sha 的最小/最大长度（与 `sync_video.cover_sha` 的 8~64 位 hex 口径一致）。
pub const COVER_SHA_MIN: usize = 8;
pub const COVER_SHA_MAX: usize = 64;

/// 封面 sha 形状校验（8~64 位 hex，大小写都接受；统一按小写落盘）。
pub fn valid_sha(sha: &str) -> bool {
    (COVER_SHA_MIN..=COVER_SHA_MAX).contains(&sha.len())
        && sha.chars().all(|ch| ch.is_ascii_hexdigit())
}

/// sha256 hex（小写）。
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// 缓存目录（不创建）。
pub fn cache_dir(app_data: &Path) -> PathBuf {
    app_data.join(COVER_CACHE_SUBDIR)
}

fn extension_for(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        "png"
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        "jpg"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "webp"
    } else {
        "jpg"
    }
}

/// 已经缓存的封面路径（按 jpg/png/webp 顺序找；找到且非空才算命中）。
pub fn lookup(app_data: &Path, sha: &str) -> Option<PathBuf> {
    if !valid_sha(sha) {
        return None;
    }
    let sha = sha.trim().to_ascii_lowercase();
    let dir = cache_dir(app_data);
    for extension in ["jpg", "png", "webp"] {
        let path = dir.join(format!("{sha}.{extension}"));
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.is_file() && meta.len() > 0 {
                return Some(path);
            }
        }
    }
    None
}

/// 校验并落盘。**哈希不符时返回 Err 且不留下任何文件**。
///
/// 同一 sha 已经存在合法文件时直接返回旧路径（同一张图只存一份）。
pub fn store_verified(app_data: &Path, sha: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    if !valid_sha(sha) {
        return Err(format!("封面 sha 形状不合法：{sha:?}"));
    }
    let expected = sha.trim().to_ascii_lowercase();
    if bytes.is_empty() {
        return Err("下载到的封面是空的".to_string());
    }
    // 20 MiB 上限：封面不可能是这个量级，防止坏消息把磁盘写满。
    if bytes.len() > 20 * 1024 * 1024 {
        return Err(format!("封面过大：{} 字节", bytes.len()));
    }
    let actual = sha256_hex(bytes);
    if actual != expected {
        return Err(format!(
            "封面哈希不符：期望 {expected}，实际 {actual}（不显示错误封面）"
        ));
    }
    if let Some(existing) = lookup(app_data, &expected) {
        return Ok(existing);
    }
    let dir = cache_dir(app_data);
    std::fs::create_dir_all(&dir).map_err(|error| format!("建封面缓存目录失败：{error}"))?;
    let extension = extension_for(bytes);
    let target = dir.join(format!("{expected}.{extension}"));
    let temp = dir.join(format!(
        "{expected}.{extension}.tmp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.subsec_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&temp, bytes).map_err(|error| format!("写封面缓存临时文件失败：{error}"))?;
    if let Err(error) = std::fs::rename(&temp, &target) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("封面缓存改名失败：{error}"));
    }
    Ok(target)
}

/// 清理不再被任何视频引用的缓存文件（`referenced` = 当前 live cover_sha 集合）。
///
/// `cutoff_ms` 之前修改的文件才删：刚下载、引用还没写进 DB 的图不能被误删。
/// 返回删除的文件数。
pub fn prune_unreferenced(
    app_data: &Path,
    referenced: &HashSet<String>,
    cutoff_ms: i64,
) -> Result<usize, String> {
    let dir = cache_dir(app_data);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(0);
    };
    let mut deleted = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        let Some(stem) = name.split('.').next() else {
            continue;
        };
        if referenced.contains(&stem.to_ascii_lowercase()) {
            continue;
        }
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);
        if cutoff_ms <= 0 || modified_ms > cutoff_ms {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// 缓存盘点（报告/诊断用）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CoverCacheReport {
    pub dir: String,
    pub files: usize,
    pub bytes: u64,
    pub referenced: usize,
    pub orphan_files: usize,
}

pub fn report(app_data: &Path, referenced: &HashSet<String>) -> CoverCacheReport {
    let dir = cache_dir(app_data);
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut orphan_files = 0usize;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            files += 1;
            bytes += meta.len();
            let name = entry.file_name().to_string_lossy().to_string();
            let stem = name.split('.').next().unwrap_or("").to_ascii_lowercase();
            if !referenced.contains(&stem) {
                orphan_files += 1;
            }
        }
    }
    CoverCacheReport {
        dir: dir.to_string_lossy().to_string(),
        files,
        bytes,
        referenced: referenced.len(),
        orphan_files,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("临时目录");
        std::fs::create_dir_all(cache_dir(dir.path())).expect("建缓存目录");
        let _ = tag;
        dir
    }

    const JPG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3, 4, 5];

    #[test]
    fn sha_shape_is_strict_enough_for_cover_ops() {
        assert!(valid_sha("deadbeef"));
        assert!(valid_sha(&"a".repeat(64)));
        assert!(!valid_sha(""));
        assert!(!valid_sha("deadbee"), "7 位太短");
        assert!(!valid_sha(&"z".repeat(64)), "非 hex 必须拒绝");
        assert!(!valid_sha(" deadbeef "), "带空格不合法");
    }

    #[test]
    fn store_rejects_a_hash_mismatch_without_writing_anything() {
        let dir = temp_dir("mismatch");
        let error = store_verified(dir.path(), "deadbeef", JPG).expect_err("哈希不符");
        assert!(error.contains("哈希不符"), "{error}");
        assert!(lookup(dir.path(), "deadbeef").is_none(), "不能留下错误封面");
        let files = std::fs::read_dir(cache_dir(dir.path()))
            .expect("读目录")
            .count();
        assert_eq!(files, 0, "临时文件也必须清掉");
    }

    #[test]
    fn store_verifies_and_only_keeps_one_file_per_sha() {
        let dir = temp_dir("store");
        let sha = sha256_hex(JPG);
        let first = store_verified(dir.path(), &sha, JPG).expect("落盘");
        assert!(first.exists());
        assert_eq!(lookup(dir.path(), &sha).as_deref(), Some(first.as_path()));
        // 同一张图再写一次：不新增文件
        let second = store_verified(dir.path(), &sha, JPG).expect("再落盘");
        assert_eq!(first, second);
        let files = std::fs::read_dir(cache_dir(dir.path()))
            .expect("读目录")
            .count();
        assert_eq!(files, 1);
    }

    #[test]
    fn uppercase_sha_is_normalized_to_lowercase() {
        let dir = temp_dir("upper");
        let sha = sha256_hex(JPG).to_ascii_uppercase();
        let path = store_verified(dir.path(), &sha, JPG).expect("大写 sha");
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            format!("{}.jpg", sha.to_ascii_lowercase())
        );
        assert!(lookup(dir.path(), &sha).is_some(), "大小写都能命中");
    }

    #[test]
    fn prune_only_removes_unreferenced_and_old_files() {
        let dir = temp_dir("prune");
        let old_sha = sha256_hex(JPG);
        let old_path = store_verified(dir.path(), &old_sha, JPG).expect("旧图");
        // 把它标记成很旧
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400 * 30);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&old_path)
            .expect("打开");
        let _ = file.set_modified(long_ago);
        drop(file);

        let mut referenced = HashSet::new();
        referenced.insert(old_sha.clone());
        assert_eq!(
            prune_unreferenced(dir.path(), &referenced, i64::MAX).expect("prune"),
            0,
            "被引用的不能删"
        );

        // 换成“不再被引用”
        let mut empty = HashSet::new();
        assert_eq!(
            prune_unreferenced(dir.path(), &empty, 0).expect("prune"),
            0,
            "cutoff=0 不按时间淘汰"
        );
        let cutoff = (std::time::SystemTime::now() - std::time::Duration::from_secs(86_400))
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        assert_eq!(
            prune_unreferenced(dir.path(), &empty, cutoff).expect("prune"),
            1
        );
        empty.insert("x".to_string());
    }
}
