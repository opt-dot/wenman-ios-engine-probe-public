//! 列表排序键 —— 照抄 Poweramp（包里）的做法。
//!
//! ## 为什么要有这个模块
//!
//! 原版**不在界面里排序**：排序键是**导入时就写进列**的，列表查询用
//! `ORDER BY <那一列>` 交给 SQLite（证据见 `E:\file\PowerAMP\_apk\列表排序-解包.md`）：
//!
//! * `Lׅ/JX;.O:(I)Ljava/lang/String;` @ `0x427d04` —— 排序方式 → ORDER BY 子句；
//! * `Lׅ/JX;.f:()[I` @ `0x4282cc` —— 16 个排序项 = `(字符串资源 id, 排序方式, 备注)` 三元组；
//! * `Lׅ/ub;.<init>` @ `0x5efb76` —— 扫描器建实体时用 `Pattern.compile("^(the|an|a)\\s+", 2)`
//!   把**开头的英文冠词**剥掉，再写进 `albums.album_sort` / `artists.artist_sort` /
//!   `composers.composer_sort` / `folders.sort_path` 这些**排序键列**；
//! * 建了索引 `(album_sort COLLATE NOCASE)` 等，所以 `ORDER BY` 走索引、不用每次排。
//!
//! 我们这边原来是**前端 JS 排**（`AudioAllSongs.tsx` 的 `compareByTitle`），
//! 只在拿到数据那一刻排一次，新扫进来的歌就跑到末尾 —— 这正是用户报的问题。
//!
//! ## 键长什么样
//!
//! ```text
//!  <组><正文>
//!   │   └─ 拉丁直接小写；汉字展开成拼音（音节 + 末尾声调数字，音节间一个空格）
//!   └─ '0' = 数字、'1' = 拉丁字母、'2' = 其他（汉字等）
//! ```
//!
//! 组前缀不是我们自己加的规矩，而是复刻原版索引条的字母表顺序
//! `"0ABCDEFGHIJKLMNOPQRSTUVWXYZ#"`（`AudioAllSongs.tsx` 的 `ALPHABET`
//! 与 `azKeyOf` 都来自它）：数字 → 拉丁 → 其他。
//! SQLite 的 `NOCASE`/`BINARY` 对 UTF-8 就是**码位序**，汉字天然排在拉丁之后，
//! 所以不加前缀也能得到同样的「数字 < 拉丁 < 汉字」大序；
//! 前缀是把它**写死**，免得换 collation 时行为漂移。
//!
//! 例：
//!
//! | 标题 | 键 |
//! |---|---|
//! | `The Wall` | `1wall` |
//! | `A Believer` | `1believer` |
//! | `All 2 U` | `1all2u` |
//! | `爱` | `2ai4 ` |
//! | `白月光与朱砂痣` | `2bai2 yue4 guang1 yu3 zhu1 sha1 zhi4 ` |
//!
//! **声调要保留**：白(`bai2` 月光…) 排在 百(`bai3` 花) 前面；只比无声调拼音会反过来
//! （`hua1` < `yue4`）。
//!
//! ## ⚠️ 这是「等效做法」，不是逐字节照搬
//!
//! 原版的拼音顺序**不是**它自己在 SQL 里算的：包里既没有 `Collator`
//! （`classes.dex` 全文 0 命中），也没有任何拼音表（`classes.dex` 里最长的一段
//! 连续汉字只有 7 个字，`libpowerampcore.so` 里 `pinyin/zhong/zhuang` 全 0 命中），
//! 排序子句用的是 `COLLATE NOCASE`。可真机 dump 的中文顺序**确实是拼音序**
//! （爱 → 白月光 → 百花香 → 超能力 → 臣妾告退 → 大鱼 → 光年之外）。
//! 也就是说拼音来自 **Android SQLite 那一层的本地化 collation**，不在 APK 里。
//!
//! Tauri/Rust 这边没有那个 collation，所以改用「**导入时算好拼音键存列**」这个
//! 与原版同构、且不依赖运行环境的做法。多音字统一取首读音，与原版可能有差异 ——
//! 这是唯一已知的口径差。

use crate::pinyin::han_pinyin;

/// 开头要忽略的英文冠词 —— 逐字照抄包里那条正则 `^(the|an|a)\s+`
/// （`Lׅ/ub;.<init>` @ `0x5efb76`，`Pattern.compile(str, 2)`，2 = CASE_INSENSITIVE）。
const ARTICLES: [&str; 3] = ["the ", "an ", "a "];

/// 汉字之间的分隔符。
///
/// 用空格是因为它（0x20）排在所有字母和数字之前，于是
/// `西安 → "xi an "` 排在 `现 → "xian "` 前面 —— 与传统拼音序一致；
/// 换成 `-`/`:` 之类也能排对，但它们会让键在 SQLite 里按 ASCII 序插进拉丁段，
/// 不利于人工看键。
const SYL_SEP: char = ' ';

/// 去掉开头的英文冠词（大小写不敏感），返回剩余部分（已 `trim`）。
///
/// 原版这一步在 `Lׅ/ub;` 里对 **artist / album / album_artist / composer / folders.path**
/// 都做；我们只对「所有歌曲」列表要用的标题做。
fn strip_article(text: &str) -> &str {
    let trimmed = text.trim();
    for a in ARTICLES {
        let n = a.len();
        // ⚠️ 不用 `to_lowercase()` 再切片：非 ASCII 字符小写后**字节长度会变**
        //    （`İ` → `i̇` 是两个码位），按字节切会切坏。这里直接按 ASCII 无大小写比。
        if n <= trimmed.len()
            && trimmed.is_char_boundary(n)
            && trimmed.as_bytes()[..n].eq_ignore_ascii_case(a.as_bytes())
        {
            return trimmed[n..].trim_start();
        }
    }
    trimmed
}

/// 是否是「有意义的字符」：字母 / 数字（含带音标的拉丁字母、汉字、假名、谚文）。
///
/// 标点和空白一律**跳过**，避免 `《A》` 和 `A` 排到两个地方去。
fn is_significant(ch: char) -> bool {
    ch.is_alphanumeric()
}

/// 分组的字符：`0` 数字 / `1` 拉丁 / `2` 其他。
///
/// 与前端 `azKeyOf`（索引条）保持同一口径：**只有 ASCII 的 0-9 / A-Z 进前两组**，
/// 带音标的拉丁字母（`Ä`）和汉字一样落 `#` 那一组 —— 索引条上也确实是这么显示的。
/// 顺序等于原版索引条字母表 `0ABCDEFGHIJKLMNOPQRSTUVWXYZ#`。
pub fn group_of(ch: char) -> char {
    if ch.is_ascii_digit() {
        '0'
    } else if ch.is_ascii_alphabetic() {
        '1'
    } else {
        '2'
    }
}

/// 排序键。见模块头注释。
pub fn sort_key(text: &str) -> String {
    let body_src = strip_article(text);

    let mut first: Option<char> = None;
    let mut body = String::with_capacity(body_src.len() + 8);
    for ch in body_src.chars() {
        if !is_significant(ch) {
            continue;
        }
        if first.is_none() {
            first = Some(ch);
        }
        if let Some(syl) = han_pinyin(ch) {
            body.push_str(syl);
            body.push(SYL_SEP);
        } else if ch.is_ascii_uppercase() {
            body.push(ch.to_ascii_lowercase());
        } else if ch.is_ascii() {
            body.push(ch);
        } else {
            // 非 ASCII（`Ä` / 假名 / 谚文…）：小写化后原样留着 —— 丢掉的话
            // `Ärger` 会变成 `rger`，跟 `Rger` 撞一起。
            for c in ch.to_lowercase() {
                body.push(c);
            }
        }
    }

    let group = match first {
        Some(ch) => group_of(ch),
        None => '2',
    };
    let mut out = String::with_capacity(body.len() + 1);
    out.push(group);
    out.push_str(&body);
    out
}

/// 排序键的入口：标题为空时按文件名（对应 SQL 里的 `IFNULL(title, file_name)`）。
pub fn sort_key_title(title: Option<&str>, file_name: &str) -> String {
    match title {
        Some(t) if !t.trim().is_empty() => sort_key(t),
        _ => sort_key(file_name),
    }
}

/// 索引条上的那一个字母：`0`..`9` / `A`..`Z` / `#`。
///
/// 与前端 `AudioAllSongs.tsx` 的 `azKeyOf` 必须给出同一个答案
/// （那边是显示用的，这边可以用来做「跳到某段」的服务端计算）。
pub fn az_key(text: &str) -> char {
    let src = strip_article(text);
    for ch in src.chars() {
        if !is_significant(ch) {
            continue;
        }
        if ch.is_ascii_digit() {
            return ch;
        }
        if ch.is_ascii_alphabetic() {
            return ch.to_ascii_uppercase();
        }
        // 汉字：用拼音首字母；表里没有就落 `#`
        if let Some(syl) = han_pinyin(ch) {
            if let Some(c) = syl.chars().next() {
                return c.to_ascii_uppercase();
            }
        }
        return '#';
    }
    '#'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_leading_english_articles() {
        assert_eq!(sort_key("The Wall"), "1wall");
        assert_eq!(sort_key("the wall"), "1wall");
        assert_eq!(sort_key("A Believer"), "1believer");
        assert_eq!(sort_key("AN Apple"), "1apple");
        // 只有独立成词的冠词才剥：`Apple` 不能被剥成 `pple`
        assert_eq!(sort_key("Apple"), "1apple");
        assert_eq!(sort_key("Theremin"), "1theremin");
        // 非 ASCII 开头不许 panic（`strip_article` 不许按字节切坏码位）
        assert_eq!(sort_key("Ärger"), "2ärger");
        // 前后空白不影响剥冠词；但光秃秃一个 `the` 不算「冠词 + 词」，照旧保留
        assert_eq!(sort_key("   The   Wall   "), "1wall");
        assert_eq!(sort_key("the"), "1the");
    }

    #[test]
    fn groups_digits_latin_then_cjk() {
        assert_eq!(sort_key("12 Songs"), "012songs");
        assert_eq!(sort_key("All 2 U"), "1all2u");
        assert_eq!(sort_key("爱"), "2ai4 ");
        // 数字 < 拉丁 < 汉字，与索引条字母表 `0A..Z#` 一致
        assert!(sort_key("12 Songs") < sort_key("All 2 U"));
        assert!(sort_key("Zoo") < sort_key("爱"));
    }

    #[test]
    fn cjk_is_pinyin_ordered() {
        // 真机 dump 的中文段顺序（见 `列表排序-解包.md`）。
        // 注意「白月光与朱砂痣 < 百花香」只在**带声调**时才成立
        // （bai2… < bai3…）；只比无声调拼音会反过来（hua1 < yue4）。
        // 已用 `Intl.Collator('zh')` 复核过 ICU 也是这个顺序。
        let dump = ["爱", "白月光与朱砂痣", "百花香", "超能力", "臣妾告退", "大鱼", "光年之外"];
        let want: Vec<String> = dump.iter().map(|s| sort_key(s)).collect();
        let mut got = want.clone();
        got.sort();
        assert_eq!(got, want, "拼音序必须是：{}", dump.join(" < "));
    }

    #[test]
    fn az_key_matches_index_bar() {
        assert_eq!(az_key("12 Songs"), '1');
        assert_eq!(az_key("All 2 U"), 'A');
        assert_eq!(az_key("The Wall"), 'W');
        assert_eq!(az_key("爱"), 'A'); // 拼音 ai → A
        assert_eq!(az_key("光年之外"), 'G');
        assert_eq!(az_key(""), '#');
    }

    #[test]
    fn title_falls_back_to_file_name() {
        assert_eq!(sort_key_title(Some("爱"), "x.mp3"), sort_key("爱"));
        assert_eq!(sort_key_title(None, "爱.mp3"), sort_key("爱.mp3"));
        assert_eq!(sort_key_title(Some("   "), "Believer.mp3"), sort_key("Believer.mp3"));
    }
}
