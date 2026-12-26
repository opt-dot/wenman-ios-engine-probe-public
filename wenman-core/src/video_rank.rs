//! 视频墙排序引擎：F1~F8 归一化打分 + 加权求和 + 硬规则。
//!
//! ## 为什么要有它
//!
//! 老规则只有一句 `ORDER BY COALESCE(progress.updated_at, created_at) DESC`：
//! 看过的、刚加的全挤在一起，看完的还会永远停在前面。用户要的是"打开就能看
//! 到当下最该看的那几部"，所以改成**多特征加权**。
//!
//! ## 特征（全部先归一化到 0~1，再乘权重）
//!
//! | 编号 | 特征 | 含义 | 权重 |
//! |---|---|---|---|
//! | F1 | 最近播放 | 指数衰减（14 天半衰期） | 0.27 |
//! | F2 | 观看次数 | `log1p(views_total)` 压缩后归一 | 0.19 |
//! | F3 | 加入时间 | 指数衰减（45 天半衰期） | 0.15 |
//! | F4 | 续播价值 | 平滑曲线：50% 最高，临近结尾降权 | 0.17 |
//! | F5 | 播放密度 | `log1p(views/age_days)` 压缩后归一 | 0.06 |
//! | F6 | 清晰度 | `min(宽,高)` 归一（竖屏不虚高）；未知 0.4 | 0.06 |
//! | F7 | 资料完整度 | 有封面 / 有时长 / 标题不是占位 | 0.05 |
//! | F8 | 稳定抖动 | 不进加权分，只在**同分**时按 id 哈希决定先后 | 0（兜底） |
//!
//! 归一化统一用 min-max（全集内），范围退化为 0 时取 0。
//! **硬规则**（不进权重）：
//! * 置顶 `pinned`：永远排在所有未置顶之前，置顶内部仍按当前预设排；
//! * 隐藏 `hidden`：由界面过滤，不进海报墙（数据仍保留，可随时恢复）。
//!
//! ## 预设
//!
//! * `default`     —— 上面的加权分；
//! * `stale`       —— 很久没看：`la` 升序（从没看过的最前），再按加入时间升序；
//! * `most_watched`—— 最多观看：`views_total` 降序，再按 `la` 降序；
//! * `newest`      —— 最新上传：`at` 降序。
//!
//! 四个预设都先套置顶规则，保证"置顶的永远在最上面"。

use serde::{Deserialize, Serialize};

use crate::store::VideoItemRow;

/// 排序预设。前端传字符串，解析失败一律退回默认。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortMode {
    Default,
    Stale,
    MostWatched,
    Newest,
}

impl Default for SortMode {
    fn default() -> Self {
        Self::Default
    }
}

impl SortMode {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "stale" | "long_time_no_see" | "很久没看" => Self::Stale,
            "most_watched" | "most_watched_first" | "最多观看" => Self::MostWatched,
            "newest" | "latest" | "最新上传" => Self::Newest,
            _ => Self::Default,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Stale => "stale",
            Self::MostWatched => "most_watched",
            Self::Newest => "newest",
        }
    }
}

/// 权重表（改这里就能调排序，界面不用动）。
///
/// 顺序：最近播放 / 观看次数 / 加入时间 / 续播价值 / 播放密度 / 清晰度 / 资料完整度 / 稳定抖动。
/// 调整思路（对比旧版）：
/// * 最近播放从"原始时间 min-max"改成**指数衰减**（14 天半衰期）——两周没看自然下沉，
///   不会被一次播放永远顶在前面；
/// * 观看次数/播放密度改成 **log1p 压缩**——245 部里少数 50+ 次的视频不再把别人压成 0；
/// * 续播价值从"一半=1 / 看完=0.2"改成**平滑曲线**（50% 最高、临近结尾降到 0.15），
///   拖到 90% 但没看完的仍然值得推荐；
/// * 清晰度改用 **min(宽,高)**（竖屏 720×1280 不再被当成 1080p 满分）；
/// * 新入库仍是衰减（45 天半衰期），保证刚加的片子有曝光但不长期霸榜。
pub const WEIGHTS: [f64; 8] = [0.28, 0.19, 0.15, 0.17, 0.06, 0.06, 0.05, 0.0];

const DAY_MS: f64 = 86_400_000.0;
/// 最近播放的半衰期（天）
const PLAYED_HALF_LIFE_DAYS: f64 = 14.0;
/// 新入库的半衰期（天）
const ADDED_HALF_LIFE_DAYS: f64 = 45.0;

/// 指数衰减：`0.5 ^ (days / half_life)`，days=0 → 1，days=half_life → 0.5。
fn decay(days: f64, half_life_days: f64) -> f64 {
    (0.5f64).powf(days.max(0.0) / half_life_days.max(0.1))
}

/// 单部视频的原始特征（打分前先算出来，避免重复取字段）。
struct Features {
    last_played: f64,
    views: f64,
    added: f64,
    resume: f64,
    velocity: f64,
    quality: f64,
    complete: f64,
    jitter: f64,
}

fn features(row: &VideoItemRow, now_ms: i64) -> Features {
    let added_at = row.created_at.max(0);
    let age_days = ((now_ms - added_at) as f64 / DAY_MS).max(0.0);
    let played_at = row.last_played_at.max(0);
    let views = row.views_total.max(0) as f64;

    // F1：最近播放 → 指数衰减（两周半衰期）；从没看过 = 0。
    let last_played = if played_at > 0 {
        let played_age_days = ((now_ms - played_at) as f64 / DAY_MS).max(0.0);
        decay(played_age_days, PLAYED_HALF_LIFE_DAYS)
    } else {
        0.0
    };

    // F4：续播价值 —— 50% 附近最高，临近结尾快速降权，看完的只留一点点。
    let resume = if row.position_ms > 0 && row.duration_ms > 0 {
        let ratio = (row.position_ms as f64 / row.duration_ms as f64).clamp(0.0, 1.0);
        if ratio >= 0.98 {
            0.15
        } else {
            let centered = 1.0 - ((ratio - 0.5).abs() * 2.0).clamp(0.0, 1.0);
            0.3 + 0.7 * centered
        }
    } else {
        0.0
    };

    // F6：清晰度用 min(宽,高)，竖屏不会被 1280 的高度虚高成 1080p。
    let quality = match (row.width, row.height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => {
            (width.min(height) as f64 / 1080.0).clamp(0.05, 1.0)
        }
        (_, Some(height)) if height > 0 => (height as f64 / 1080.0).clamp(0.05, 1.0),
        (Some(width), _) if width > 0 => (width as f64 / 1080.0).clamp(0.05, 1.0),
        _ => 0.4,
    };

    Features {
        last_played,
        // F2：观看次数先 log1p，避免长尾把别人压没。
        views: (views + 1.0).ln(),
        // F3：新入库衰减。
        added: decay(age_days, ADDED_HALF_LIFE_DAYS),
        resume,
        // F5：播放密度也 log1p；新片分母至少 1 天。
        velocity: ((views / age_days.max(1.0)) + 1.0).ln(),
        quality,
        complete: {
            let mut value = 0.0;
            if row
                .cover_msg
                .map(|value| value > 0)
                .unwrap_or(false)
            {
                value += 0.5;
            }
            if row.duration_ms > 0 {
                value += 0.3;
            }
            if !row.title.trim().is_empty() && row.title != "视频" {
                value += 0.2;
            }
            value
        },
        // F8：稳定哈希，只为打散同分，不做归一化（绝对值 0~1）。
        jitter: {
            let mut x = row.doc_id.unwrap_or(row.id).max(0) as u64;
            x ^= x >> 33;
            x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
            x ^= x >> 33;
            x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
            x ^= x >> 33;
            (x % 10_000) as f64 / 10_000.0
        },
    }
}

/// 计算每行的加权得分。
///
/// 只有 `views` / `velocity` 仍然依赖集合内的最大值做归一化（都先 log1p 压缩），
/// 其余特征都是**绝对分数**——新增/删除一条视频不会让整面墙的排序大跳。
fn scores(rows: &[VideoItemRow], now_ms: i64) -> Vec<f64> {
    if rows.is_empty() {
        return Vec::new();
    }
    let features: Vec<Features> = rows.iter().map(|row| features(row, now_ms)).collect();
    let max_views = features
        .iter()
        .map(|feature| feature.views)
        .fold(0.0f64, f64::max)
        .max(1e-9);
    let max_velocity = features
        .iter()
        .map(|feature| feature.velocity)
        .fold(0.0f64, f64::max)
        .max(1e-9);
    features
        .iter()
        .map(|feature| {
            let views = (feature.views / max_views).clamp(0.0, 1.0);
            let velocity = (feature.velocity / max_velocity).clamp(0.0, 1.0);
            feature.last_played * WEIGHTS[0]
                + views * WEIGHTS[1]
                + feature.added * WEIGHTS[2]
                + feature.resume * WEIGHTS[3]
                + velocity * WEIGHTS[4]
                + feature.quality * WEIGHTS[5]
                + feature.complete * WEIGHTS[6]
        })
        .collect()
}

/// 原地排序。规则见模块头注释。
pub fn sort_videos(rows: &mut [VideoItemRow], mode: SortMode) {
    let now = crate::store::now_ms();
    let mut keyed: Vec<(bool, f64, f64, VideoItemRow)> = rows
        .iter()
        .cloned()
        .zip(scores(rows, now))
        .map(|(row, score)| {
            let jitter = features(&row, now).jitter;
            (row.pinned, score, jitter, row)
        })
        .collect();

    keyed.sort_by(|left, right| {
        // ① 置顶永远第一（四个预设都遵守）。
        right
            .0
            .cmp(&left.0)
            .then_with(|| match mode {
                // 同分时用稳定 jitter 打散；jitter 不参与加权分，避免"新片顺序像随机"。
                SortMode::Default => right
                    .1
                    .partial_cmp(&left.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        right
                            .2
                            .partial_cmp(&left.2)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    }),
                SortMode::Stale => {
                    // 从没看过的排最前，其中**最新入库**优先（新片先曝光）；
                    // 都看过就按「最久没看」升序。
                    match (
                        left.3.last_played_at == 0,
                        right.3.last_played_at == 0,
                    ) {
                        (true, true) => right.3.created_at.cmp(&left.3.created_at),
                        (true, false) => std::cmp::Ordering::Less,
                        (false, true) => std::cmp::Ordering::Greater,
                        (false, false) => left.3.last_played_at.cmp(&right.3.last_played_at),
                    }
                    .then(right.3.created_at.cmp(&left.3.created_at))
                }
                SortMode::MostWatched => right
                    .3
                    .views_total
                    .cmp(&left.3.views_total)
                    .then(right.3.last_played_at.cmp(&left.3.last_played_at)),
                SortMode::Newest => right.3.created_at.cmp(&left.3.created_at),
            })
            // 稳定兜底：id 大的（后入库的）靠前，保证每次刷新顺序一致。
            .then(
                right
                    .3
                    .doc_id
                    .unwrap_or(right.3.id)
                    .cmp(&left.3.doc_id.unwrap_or(left.3.id)),
            )
    });

    for (index, (_, _, _, row)) in keyed.into_iter().enumerate() {
        rows[index] = row;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64, created_at: i64, views: i64, played_at: i64, position: i64) -> VideoItemRow {
        VideoItemRow {
            id,
            title: format!("视频 {id}"),
            intro: None,
            cover_path: None,
            duration_ms: 600_000,
            width: Some(1920),
            height: Some(1080),
            codec: None,
            size_bytes: 1024,
            source_path: None,
            remote_channel_id: None,
            status: "remote".to_string(),
            created_at,
            position_ms: position,
            views_total: views,
            pinned: false,
            hidden: false,
            last_played_at: played_at,
            doc_id: Some(id),
            cover_msg: None,
        }
    }

    #[test]
    fn newest_mode_sorts_by_added_time() {
        let mut rows = vec![row(1, 100, 0, 0, 0), row(2, 300, 0, 0, 0), row(3, 200, 0, 0, 0)];
        sort_videos(&mut rows, SortMode::Newest);
        assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), vec![2, 3, 1]);
    }

    #[test]
    fn stale_mode_puts_never_played_first() {
        let mut rows = vec![
            row(1, 100, 5, 900, 0),
            row(2, 100, 0, 0, 0),
            row(3, 100, 1, 500, 0),
        ];
        sort_videos(&mut rows, SortMode::Stale);
        assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), vec![2, 3, 1]);
    }

    #[test]
    fn pinned_always_first() {
        let mut rows = vec![row(1, 900, 99, 900, 0), row(2, 1, 0, 0, 0)];
        rows[1].pinned = true;
        sort_videos(&mut rows, SortMode::Newest);
        assert_eq!(rows[0].id, 2);
    }

    #[test]
    fn most_watched_orders_by_views() {
        let mut rows = vec![row(1, 100, 3, 0, 0), row(2, 100, 9, 0, 0), row(3, 100, 5, 0, 0)];
        sort_videos(&mut rows, SortMode::MostWatched);
        assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), vec![2, 3, 1]);
    }

    #[test]
    fn new_unwatched_ranks_above_old_unwatched() {
        let now = 10_000_000_000i64;
        let new = row(1, now - 1000, 0, 0, 0);
        let old = row(2, now - 365 * DAY_MS as i64, 0, 0, 0);
        let scores = scores(&[new, old], now);
        assert!(scores[0] > scores[1], "新入库的未看视频应该排在一年前的未看视频前面");
    }

    #[test]
    fn portrait_video_does_not_get_full_quality() {
        let now = 10_000_000_000i64;
        let mut portrait = row(1, now, 0, 0, 0);
        portrait.width = Some(720);
        portrait.height = Some(1280);
        let mut landscape = row(2, now, 0, 0, 0);
        landscape.width = Some(1920);
        landscape.height = Some(1080);
        assert!(
            features(&portrait, now).quality < features(&landscape, now).quality,
            "720×1280 的清晰度不应高于 1920×1080"
        );
    }

    #[test]
    fn half_watched_beats_near_end() {
        let now = 10_000_000_000i64;
        let half = row(1, now - DAY_MS as i64, 1, now - 1000, 300_000);
        let near_end = row(2, now - DAY_MS as i64, 1, now - 1000, 570_000);
        let scores = scores(&[half, near_end], now);
        assert!(scores[0] > scores[1], "看到一半的续播价值应高于快看完的");
    }

    #[test]
    fn stale_never_played_newest_first() {
        let mut rows = vec![
            row(1, 100, 0, 0, 0),
            row(2, 900, 0, 0, 0),
            row(3, 500, 1, 10_000, 0),
        ];
        sort_videos(&mut rows, SortMode::Stale);
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![2, 1, 3],
            "从没看过的按最新入库优先，看过的排后面"
        );
    }

    #[test]
    fn finished_videos_score_lower_than_half_watched() {
        let now = 10_000_000_000i64;
        // 同样观看数/加入时间：看了一半的应该比看完的得分高。
        let half = row(1, now - DAY_MS as i64, 1, now - 1000, 300_000);
        let done = row(2, now - DAY_MS as i64, 1, now - 1000, 600_000);
        let scores = scores(&[half, done], now);
        assert!(scores[0] > scores[1]);
    }
}
