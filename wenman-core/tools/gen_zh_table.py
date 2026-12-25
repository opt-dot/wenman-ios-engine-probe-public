"""从 zhconv 的转换结果生成 wenman-core/src/zh.rs。

思路：逐字跑一遍 zhconv 的 zh-hant / zh-hans 转换，只保留"单字转换后不同"的映射，
生成两张按 key 排序的静态表（简体→繁体、繁体→简体），Rust 侧二分查找。
"""
import pathlib
import zhconv

pairs_s2t = {}
pairs_t2s = {}
total = 0
for code in range(0x3400, 0xA000):
    ch = chr(code)
    total += 1
    trad = zhconv.convert(ch, "zh-hant")
    simp = zhconv.convert(ch, "zh-hans")
    if len(trad) == 1 and trad != ch:
        pairs_s2t[ch] = trad
    if len(simp) == 1 and simp != ch:
        pairs_t2s[ch] = simp
# 一些常用标点/异体字不在 CJK 主区，单独补
for ch in "衆説黒悪実仮気":
    pass

s2t = sorted(pairs_s2t.items(), key=lambda item: ord(item[0]))
t2s = sorted(pairs_t2s.items(), key=lambda item: ord(item[0]))

lines = []
lines.append("//! 简繁转换（单字映射，表由 zhconv 生成，见 tools/gen_zh_table.py）。")
lines.append("//!")
lines.append("//! 为什么需要：e-hentai 这类图库的标题在简体/繁体之间不一致，")
lines.append("//! 「没落贵族」查不到、「沒落貴族」才可能查到（也可能反过来）。")
lines.append("//! 所以检索时两种写法都要试，比对时也要先把两边折到同一个写法上。")
lines.append("")
lines.append("use std::sync::LazyLock;")
lines.append("")
lines.append(f"/// 简体 → 繁体 单字映射（{len(s2t)} 条）。")
lines.append("static S2T_TABLE: &[(char, char)] = &[")
for i in range(0, len(s2t), 8):
    chunk = s2t[i:i + 8]
    body = "".join(f"('{c}','{t}')," for c, t in chunk)
    lines.append("    " + body)
lines.append("];")
lines.append("")
lines.append(f"/// 繁体 → 简体 单字映射（{len(t2s)} 条）。")
lines.append("static T2S_TABLE: &[(char, char)] = &[")
for i in range(0, len(t2s), 8):
    chunk = t2s[i:i + 8]
    body = "".join(f"('{c}','{t}')," for c, t in chunk)
    lines.append("    " + body)
lines.append("];")
lines.append("")
lines.append('''fn convert(table: &[(char, char)], text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match table.binary_search_by(|(key, _)| key.cmp(&ch)) {
            Ok(index) => out.push(table[index].1),
            Err(_) => out.push(ch),
        }
    }
    out
}

/// 折到繁体写法。已经是繁体的字不变。
pub fn to_traditional(text: &str) -> String {
    convert(S2T_TABLE, text)
}

/// 折到简体写法。已经是简体的字不变。
pub fn to_simplified(text: &str) -> String {
    convert(T2S_TABLE, text)
}

/// 转成"比对用"的规范写法：先折到简体，再由调用方做去标点/小写等处理。
pub fn canonical(text: &str) -> String {
    to_simplified(text)
}

/// 简繁两种写法是否不同（用于"要不要再多查一次"）。
pub fn has_script_variant(text: &str) -> bool {
    let traditional = to_traditional(text);
    if traditional != text {
        return true;
    }
    to_simplified(text) != text
}

/// 这句话里有没有汉字（CJK 统一表意文字）。
pub fn has_cjk(text: &str) -> bool {
    text.chars().any(|ch| ('\\u{3400}'..='\\u{9fff}').contains(&ch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_simplified_to_traditional() {
        assert_eq!(to_traditional("枫与铃"), "楓與鈴");
        assert_eq!(to_traditional("没落贵族"), "沒落貴族");
        assert_eq!(to_traditional("魔都精兵的奴隶"), "魔都精兵的奴隸");
    }

    #[test]
    fn converts_traditional_to_simplified() {
        assert_eq!(to_simplified("楓與鈴"), "枫与铃");
        assert_eq!(to_simplified("沒落貴族"), "没落贵族");
    }

    #[test]
    fn keeps_ascii_and_kana() {
        assert_eq!(to_traditional("kyockcho メイド教育"), "kyockcho メイド教育");
        assert_eq!(to_simplified("HUNTER×HUNTER"), "HUNTER×HUNTER");
    }

    #[test]
    fn canonical_folds_both_scripts() {
        assert_eq!(canonical("楓與鈴"), canonical("枫与铃"));
        assert_eq!(canonical("沒落貴族 瑠璃川椿"), canonical("没落贵族 瑠璃川椿"));
    }

    #[test]
    fn detects_script_variants() {
        assert!(has_script_variant("枫与铃"));
        assert!(has_script_variant("楓與鈴"));
        assert!(!has_script_variant("abc 123"));
    }
}''')

target = pathlib.Path(r"E:\file\wenman-src\wenman-core\src\zh.rs")
target.write_text("\n".join(lines) + "\n", encoding="utf-8")
print(f"wrote {target} : s2t={len(s2t)} t2s={len(t2s)} scanned={total}")
