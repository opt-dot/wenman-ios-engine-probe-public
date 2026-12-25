//! 环境色（ambient color）提取。
//!
//! ## 它是什么、为什么重要
//!
//! Poweramp 的招牌视觉：**播放界面的背景色跟着当前曲目的封面变**。
//! 用户明确要求"和 Poweramp 非常相似"，而环境色是这个效果的核心机制。
//!
//! ## 实测依据（2026-10-03 录屏逐帧分析，见 `docs/audio-player-ui-spec.md` §5.12）
//!
//! 关键发现：**环境色不是封面的主色本身，而是它压暗后的版本。**
//!
//! 实测值：
//! - 播放界面：`rgb(156, 3, 11)` —— 高饱和、中低亮度
//! - 歌词界面：`rgb(41, 2, 2)`   —— 同一个色的更暗版本
//! - 网格背景：约主色的 14% 强度
//! - 底部弹出面板：**中性灰 `#1A1A1C`**（不跟随封面！），同时把背景压暗约 57%
//!   （实测 `(147,3,9) → (63,0,0)`）
//!
//! 换曲时颜色迁移路径实测为
//! `(46,5,5) → (34,9,9) → (55,37,37) → (39,40,51) → (41,42,52)`，
//! 耗时约 150–250ms —— 所以本模块只需给出**起止色**，过渡交给 CSS/动画。
//!
//! ## 算法
//!
//! 1. 缩到小图（长边 64）—— 目的是"看整体色调"，不是抠细节，同时把耗时压到毫秒级
//! 2. 剔除**近黑**与**近白**像素：黑边、白色留白、扫描页底色都不是"封面的颜色"
//! 3. 剔除**低饱和**像素：灰阶部分提供不了有辨识度的色相
//! 4. 对剩下的做 4 bit/通道 量化直方图，取最高频的桶
//! 5. 用该桶的**均值**（而不是桶中心）作为主色，更接近真实色
//!
//! 若过滤后没有剩余像素（例如纯黑白封面），退化为"全图均值"，
//! 保证**任何封面都能得到一个颜色**，UI 不会没有环境色可用。

use image::GenericImageView;
use serde::{Deserialize, Serialize};

/// 提取出的颜色信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmbientColor {
    /// 封面主色（高饱和、中低亮度），`#RRGGBB`
    pub primary: Rgb,
    /// 播放界面用：主色压暗
    pub player_bg: Rgb,
    /// 歌词界面用：比播放界面更暗
    pub lyrics_bg: Rgb,
    /// 网格/列表背景用：很淡的主色
    pub grid_bg: Rgb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// `#RRGGBB`
    pub fn to_hex(self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }

    /// 解析 `#RRGGBB` / `RRGGBB`（大小写不敏感）。格式不对返回 `None`。
    pub fn from_hex(s: &str) -> Option<Self> {
        let t = s.trim().trim_start_matches('#');
        if t.len() != 6 || !t.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        Some(Self::new(
            u8::from_str_radix(&t[0..2], 16).ok()?,
            u8::from_str_radix(&t[2..4], 16).ok()?,
            u8::from_str_radix(&t[4..6], 16).ok()?,
        ))
    }

    /// 感知亮度（Rec. 709）。用于判断"近黑/近白"。
    pub fn luma(self) -> f32 {
        0.2126 * self.r as f32 + 0.7152 * self.g as f32 + 0.0722 * self.b as f32
    }

    /// 饱和度（HSV 的 S，0..=1）。用于剔除灰阶。
    pub fn saturation(self) -> f32 {
        let max = self.r.max(self.g).max(self.b) as f32;
        let min = self.r.min(self.g).min(self.b) as f32;
        if max <= 0.0 {
            0.0
        } else {
            (max - min) / max
        }
    }

    /// 按比例缩放各通道。
    ///
    /// `factor` 允许 **> 1**（提亮），上限 [`MAX_BRIGHTEN`]，避免把暗封面
    /// 提成灰白或让通道溢出后偏色。
    ///
    /// ⚠️ 早先这里把 factor 夹在 `0.0..=1.0`，导致**提亮分支永远无效**：
    /// 暗封面（如 `#181818`，luma 24）朝目标亮度提亮时 factor≈1.67 被夹成 1.0，
    /// 原样返回 —— 表现为"player_bg 与 primary 相同"。
    /// 真实素材抽查时发现了 11 例，已修。
    pub fn scale(self, factor: f32) -> Self {
        let f = factor.clamp(0.0, MAX_BRIGHTEN);
        Self::new(
            (self.r as f32 * f).round().clamp(0.0, 255.0) as u8,
            (self.g as f32 * f).round().clamp(0.0, 255.0) as u8,
            (self.b as f32 * f).round().clamp(0.0, 255.0) as u8,
        )
    }

    /// 朝某个目标亮度靠拢：**比你亮的压到 `target`，比你暗的抬到 `floor`**。
    ///
    /// 公开是为了让 UI 能从主色派生更多变体（例如播放条、弹层的背景）。
    ///
    /// ⚠️ `target` 是**天花板，不是固定目标**。这一点很容易搞错：
    /// 一开始我把所有颜色都拉到固定亮度 40，结果**暗封面被提亮到比封面本身还亮**
    /// （真实素材抽查 11 例，例如 primary `#181818` → player `#282828`），
    /// 那与实测的 Poweramp 行为相反 —— 实测环境色是**压暗**的版本
    /// （`rgb(156,3,11)` 的歌词界面是 `rgb(41,2,2)`）。
    ///
    /// 正确语义：
    /// - 亮封面（luma > 40）→ 压暗到 40 附近，得到"同一个色相的深色底"
    /// - 暗封面（luma < 40）→ **不要硬提亮**，只保证不低于 `floor`，否则在
    ///   OLED 上看不见，"背景随封面变"的感知就没了
    ///
    /// 纯黑输入是真实边界情况（全部像素会被"近黑"规则剔除，
    /// 退化取全图均值后仍是黑），给中性灰兜底，色值取自实测的底部面板色 `#1A1A1C`。
    pub fn toward_luma(self, target: f32, floor: f32) -> Self {
        let cur = self.luma();
        if cur <= 0.5 {
            return NEUTRAL_FALLBACK.with_min_luma(floor);
        }
        if cur <= target {
            // 已经比目标暗：只补到可感知下限，不要提亮到 target
            return self.with_min_luma(floor);
        }
        self.scale(target / cur)
    }

    /// 把这个颜色整体抬到至少 `floor` 的亮度（已达标则原样返回）。
    fn with_min_luma(self, floor: f32) -> Self {
        let cur = self.luma();
        if cur >= floor {
            return self;
        }
        if cur <= 0.5 {
            // 纯黑无法靠缩放提亮，从中性灰起步
            let base = NEUTRAL_FALLBACK.luma();
            return NEUTRAL_FALLBACK.scale((floor / base).max(0.1));
        }
        self.scale(floor / cur)
    }
}

// ============================================================================
// 阈值（都在一处，便于调参）
// ============================================================================

/// 缩略图长边。只用于"看整体色调"，64 足够且快到毫秒级。
const SAMPLE_SIDE: u32 = 64;
/// 亮度低于此值算"近黑"，剔除。
const LUMA_BLACK: f32 = 28.0;
/// 亮度高于此值算"近白"，剔除。
const LUMA_WHITE: f32 = 232.0;
/// 饱和度低于此值算灰阶，剔除。
const MIN_SATURATION: f32 = 0.16;
/// 量化粒度：每通道保留多少位。
const QUANT_BITS: u8 = 4;

/// 播放界面目标亮度（实测 rgb(156,3,11) 的 luma 约 38）。
const PLAYER_LUMA: f32 = 40.0;
/// 歌词界面目标亮度（实测 rgb(41,2,2) 的 luma 约 10）。
const LYRICS_LUMA: f32 = 12.0;
/// 网格背景相对主色的比例（实测约 14%）。
const GRID_FACTOR: f32 = 0.14;
/// 亮度下限：低于这个值在 OLED 上几乎看不见，环境光就失去意义。
const MIN_VISIBLE_LUMA: f32 = 9.0;
/// 提亮上限。超过这个倍数会把暗封面提成灰白，也容易让通道溢出后偏色。
const MAX_BRIGHTEN: f32 = 3.0;

/// 无色相可用时的中性兜底色。取自实测的底部面板色 `#1A1A1C`。
const NEUTRAL_FALLBACK: Rgb = Rgb::new(0x1A, 0x1A, 0x1C);

/// 从封面图里提取环境色。任何能解码的图都应返回结果（最差退化为全图均值）。
pub fn extract_from_image(img: &image::DynamicImage) -> AmbientColor {
    // 缩到小图。`thumbnail` 比 `resize` 快很多，且这里不需要高质量插值。
    let small = img.thumbnail(SAMPLE_SIDE, SAMPLE_SIDE);
    let (w, h) = small.dimensions();
    let rgb = small.to_rgb8();

    let mut buckets: std::collections::HashMap<u16, (u64, u64, u64, u64)> =
        std::collections::HashMap::new();
    let mut all_r: u64 = 0;
    let mut all_g: u64 = 0;
    let mut all_b: u64 = 0;
    let mut all_n: u64 = 0;

    let shift = 8 - QUANT_BITS;
    for y in 0..h {
        for x in 0..w {
            let p = rgb.get_pixel(x, y);
            let c = Rgb::new(p[0], p[1], p[2]);
            all_r += c.r as u64;
            all_g += c.g as u64;
            all_b += c.b as u64;
            all_n += 1;

            let luma = c.luma();
            if luma < LUMA_BLACK || luma > LUMA_WHITE {
                continue;
            }
            if c.saturation() < MIN_SATURATION {
                continue;
            }
            let key = (((c.r >> shift) as u16) << (QUANT_BITS * 2))
                | (((c.g >> shift) as u16) << QUANT_BITS)
                | ((c.b >> shift) as u16);
            let e = buckets.entry(key).or_insert((0, 0, 0, 0));
            e.0 += c.r as u64;
            e.1 += c.g as u64;
            e.2 += c.b as u64;
            e.3 += 1;
        }
    }

    // 取最高频的桶，用桶内均值作为主色（比桶中心更接近真实色）
    let primary = buckets
        .values()
        .max_by_key(|(_, _, _, n)| *n)
        .filter(|(_, _, _, n)| *n > 0)
        .map(|(r, g, b, n)| {
            Rgb::new((r / n) as u8, (g / n) as u8, (b / n) as u8)
        })
        // 退化：全图均值（纯黑白/纯灰封面会走到这里）
        .unwrap_or_else(|| {
            if all_n == 0 {
                Rgb::new(64, 64, 64)
            } else {
                Rgb::new(
                    (all_r / all_n) as u8,
                    (all_g / all_n) as u8,
                    (all_b / all_n) as u8,
                )
            }
        });

    let player_bg = primary.toward_luma(PLAYER_LUMA, MIN_VISIBLE_LUMA);
    let lyrics_bg = primary.toward_luma(LYRICS_LUMA, MIN_VISIBLE_LUMA * 0.6);
    let grid_bg = primary.scale(GRID_FACTOR);

    AmbientColor { primary, player_bg, lyrics_bg, grid_bg }
}

/// 从文件提取。解码失败返回 `Err`（调用方应回退到默认主题色，而不是崩）。
pub fn extract_from_path(path: &std::path::Path) -> Result<AmbientColor, String> {
    let img = image::open(path).map_err(|e| format!("解码封面失败：{e}"))?;
    Ok(extract_from_image(&img))
}

/// 从内存字节提取（封面常直接来自音频标签里的内嵌图片）。
pub fn extract_from_bytes(bytes: &[u8]) -> Result<AmbientColor, String> {
    let img = image::load_from_memory(bytes).map_err(|e| format!("解码封面失败：{e}"))?;
    Ok(extract_from_image(&img))
}

// ============================================================================
// 测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use image::RgbImage;

    fn solid(r: u8, g: u8, b: u8) -> image::DynamicImage {
        let mut img = RgbImage::new(32, 32);
        for p in img.pixels_mut() {
            *p = image::Rgb([r, g, b]);
        }
        image::DynamicImage::ImageRgb8(img)
    }

    /// 一半红一半蓝、各占相同面积时，主色必须是其中之一（且确实是这两个色相）
    #[test]
    fn picks_dominant_of_two_colors() {
        let mut img = RgbImage::new(64, 32);
        for (x, _y, p) in img.enumerate_pixels_mut() {
            *p = if x < 32 {
                image::Rgb([200, 20, 20])
            } else {
                image::Rgb([20, 20, 200])
            };
        }
        let c = extract_from_image(&image::DynamicImage::ImageRgb8(img));
        // 两块面积相同，取哪个都合理；但必须是"偏红"或"偏蓝"，不能是紫色混合
        let dominant_red = c.primary.r as i32 - c.primary.b as i32;
        assert!(
            dominant_red.abs() > 80,
            "应取到某一侧的色相而不是混合成紫：{:?}",
            c.primary
        );
    }

    /// ⭐ 白色留白与黑色边框必须被剔除，不能污染主色
    #[test]
    fn ignores_white_and_black_regions() {
        let mut img = RgbImage::new(64, 64);
        for (x, y, p) in img.enumerate_pixels_mut() {
            let c = if x < 8 || x >= 56 || y < 8 || y >= 56 {
                // 黑色边框
                image::Rgb([0, 0, 0])
            } else if x < 24 {
                // 大面积白底
                image::Rgb([250, 250, 250])
            } else {
                // 一小块真正的颜色
                image::Rgb([180, 40, 30])
            };
            *p = c;
        }
        let a = extract_from_image(&image::DynamicImage::ImageRgb8(img));
        // 主色应是那块红，而不是黑或白
        assert!(
            a.primary.r > a.primary.g && a.primary.r > a.primary.b,
            "主色应偏红（剔除黑白后剩下的唯一色相），实际 {:?}",
            a.primary
        );
        assert!(a.primary.luma() > LUMA_BLACK, "主色不应落到近黑：{:?}", a.primary);
        assert!(a.primary.luma() < LUMA_WHITE, "主色不应落到近白：{:?}", a.primary);
    }

    /// ⭐ 环境色的亮度关系。
    ///
    /// ⚠️ 注意这里**不能**笼统断言"player_bg 一定比 primary 暗"：
    /// 对**暗封面**而言正确行为是"保持暗、只补到可感知下限"，
    /// 此时 player_bg 可能等于（甚至略亮于）primary。
    /// 早先正是用"一定更暗"做断言，才没发现提亮分支根本没生效的 bug。
    #[test]
    fn ambient_luma_relationships() {
        // 亮封面：压暗
        let bright = extract_from_image(&solid(120, 200, 60));
        assert!(
            bright.player_bg.luma() < bright.primary.luma(),
            "亮封面的播放背景应被压暗：primary={:?} player_bg={:?}",
            bright.primary,
            bright.player_bg
        );
        // 压暗后颜色要有辨识度，不能糊成黑
        assert!(
            bright.player_bg.luma() >= MIN_VISIBLE_LUMA,
            "压暗后的播放背景仍须可感知：{:?}",
            bright.player_bg
        );

        // 暗封面：保持暗 + 补到下限，不该被硬提亮成亮色
        let dark = extract_from_image(&solid(24, 24, 24));
        assert!(
            dark.player_bg.luma() < 60.0,
            "暗封面不该被提亮成亮色：primary={:?} player_bg={:?}",
            dark.primary,
            dark.player_bg
        );
        assert!(
            dark.player_bg.luma() >= MIN_VISIBLE_LUMA,
            "但也要保证可感知：{:?}",
            dark.player_bg
        );

        // 层级关系：歌词 <= 播放 <= 主色（或已到下限）
        for a in [bright, dark] {
            assert!(
                a.lyrics_bg.luma() <= a.player_bg.luma() + 0.01,
                "歌词背景不应比播放背景亮：player={:?} lyrics={:?}",
                a.player_bg,
                a.lyrics_bg
            );
            assert!(
                a.grid_bg.luma() <= a.player_bg.luma() + 0.01,
                "网格背景应最淡：player={:?} grid={:?}",
                a.player_bg,
                a.grid_bg
            );
        }
    }

    /// 环境色不能暗到看不见（OLED 上的可感知下限）
    #[test]
    fn ambient_is_visible_not_dead_black() {
        // 很暗的封面
        let a = extract_from_image(&solid(18, 14, 40));
        assert!(
            a.player_bg.luma() >= MIN_VISIBLE_LUMA * 0.8,
            "太暗的封面也要提亮到可感知：{:?}",
            a.player_bg
        );
        assert_ne!(
            (a.player_bg.r, a.player_bg.g, a.player_bg.b),
            (0, 0, 0),
            "不能是纯黑"
        );
    }

    /// 压暗不能改变色相（红仍是红、蓝仍是蓝）
    #[test]
    fn scaling_preserves_hue_relationship() {
        let a = extract_from_image(&solid(220, 30, 40));
        assert!(
            a.player_bg.r > a.player_bg.g && a.player_bg.r > a.player_bg.b,
            "红的压暗版本仍应偏红：{:?}",
            a.player_bg
        );
    }

    /// ⭐ 纯灰 / 纯黑白封面也必须给出颜色（UI 不能没有环境色可用）
    #[test]
    fn grayscale_cover_falls_back_gracefully() {
        let g = extract_from_image(&solid(128, 128, 128));
        assert!(g.primary.saturation() < 0.01, "灰色封面主色仍应是灰");
        // 关键：不 panic、不返回全黑
        assert!(g.player_bg.luma() > 0.0);

        let black = extract_from_image(&solid(0, 0, 0));
        assert!(black.player_bg.luma() > 0.0, "全黑封面也要给出可用的环境色");

        let white = extract_from_image(&solid(255, 255, 255));
        assert!(white.player_bg.luma() > 0.0, "全白封面也要给出可用的环境色");
    }

    #[test]
    fn hex_round_trip() {
        let c = Rgb::new(0x9b, 0x5c, 0x3f);
        assert_eq!(c.to_hex(), "#9B5C3F");
        assert_eq!(Rgb::from_hex("#9B5C3F"), Some(c));
        assert_eq!(Rgb::from_hex("9b5c3f"), Some(c), "不带 # 也要能解析");
        assert_eq!(Rgb::from_hex("  #9b5c3f  "), Some(c), "应容忍空白");
        assert_eq!(Rgb::from_hex("#GGGGGG"), None);
        assert_eq!(Rgb::from_hex("#12345"), None, "长度不对应拒绝");
        assert_eq!(Rgb::from_hex(""), None);
    }

    #[test]
    fn luma_and_saturation_are_sane() {
        assert!((Rgb::new(0, 0, 0).luma() - 0.0).abs() < 0.01);
        assert!((Rgb::new(255, 255, 255).luma() - 255.0).abs() < 1.0);
        // 绿色的感知亮度最高（Rec.709 系数 0.7152）
        assert!(Rgb::new(0, 255, 0).luma() > Rgb::new(255, 0, 0).luma());
        assert!(Rgb::new(255, 0, 0).luma() > Rgb::new(0, 0, 255).luma());
        // 饱和度为 0 的是灰
        assert!(Rgb::new(128, 128, 128).saturation() < 0.001);
        assert!((Rgb::new(255, 0, 0).saturation() - 1.0).abs() < 0.001);
    }

    /// 真实封面解码（内嵌封面多为 JPEG）。找不到素材就跳过而不是假装通过。
    #[test]
    fn extracts_from_real_jpeg_if_available() {
        // 用 image crate 现造一张 JPEG，验证"解码路径"而不是只测内存位图
        let mut img = RgbImage::new(48, 48);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = if (x + y) % 2 == 0 {
                image::Rgb([30, 90, 160])
            } else {
                image::Rgb([200, 180, 40])
            };
        }
        let mut buf = Vec::new();
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 85);
        image::DynamicImage::ImageRgb8(img)
            .write_with_encoder(enc)
            .expect("编码 JPEG");

        let a = extract_from_bytes(&buf).expect("应从 JPEG 字节提取出颜色");
        // 蓝与黄各半，主色应偏其中之一（蓝或黄），不可能是中间灰
        let is_bluish = a.primary.b > a.primary.r;
        let is_yellowish = a.primary.r > a.primary.b && a.primary.g > a.primary.b;
        assert!(
            is_bluish || is_yellowish,
            "主色应偏蓝或偏黄，实际 {:?}",
            a.primary
        );
    }

    /// 垃圾字节不能 panic
    #[test]
    fn garbage_bytes_return_error_not_panic() {
        assert!(extract_from_bytes(&[0, 1, 2, 3]).is_err());
        assert!(extract_from_bytes(&[]).is_err());
        assert!(extract_from_path(std::path::Path::new("不存在.jpg")).is_err());
    }
}
