# -*- coding: utf-8 -*-
"""gen_pinyin_table.py — 生成 `wenman-core/src/pinyin.rs`（带声调拼音表）。

为什么要生成而不是手写
----------------------
`wenman-core/tools/gen_zh_table.py` 已经是这个套路（简繁表由 zhconv 生成）。
拼音表同理：数据量大、要可复现，所以用脚本生成，产物提交进仓库。

数据源
------
`tools/pinyin_data_raw.txt` —— mozillazg/pinyin-data 的 `pinyin.txt`
（MIT，Unicode 官方 Unihan `kMandarin` 的整理版），格式：

    U+4E00: yi1  # 一
    U+4E07: wan4,mo4  # 万

只取**第一个读音**（多音字统一取首读音 —— 这是与 ICU 已知的口径差，
见 `列表排序-解包.md` 的「替代做法」一节）。

**声调保留**：真机 dump 的中文段顺序靠它才能复现 ——
白(bai2 月光…) 排在 百(bai3 花) **前面**，只比无声调拼音会反过来（hua < yue）。
已用 `node` 的 `Intl.Collator('zh')`（与 Android SQLite 同一套 ICU 数据）复核：
两者对「爱 白月光与朱砂痣 百花香 超能力 臣妾告退 大鱼 光年之外」给出的顺序一致。

编码方式（把生成物压到 ~70KB）
------------------------------
只覆盖 **U+4E00–U+9FFF**（CJK 统一表意文字基本区，20992 个码位）——
真实曲名/歌手名里的汉字几乎都在这个区。
每个码位一个 3 位 base36 的**音节下标**（46656 档，实际 1300+ 个带声调音节），
"zzz" = 表里没有。下标串拼成一个长 `&str`（每行 100 个，带换行便于 diff）。

用法: python gen_pinyin_table.py
"""
import sys, os, io, re

HERE = os.path.dirname(os.path.abspath(__file__))
RAW = os.path.join(HERE, 'pinyin_data_raw.txt')
OUT = os.path.join(HERE, '..', 'src', 'pinyin.rs')

LO, HI = 0x4E00, 0xA000  # [LO, HI)
WIDTH = 3                # 3 位 base36
B36 = '0123456789abcdefghijklmnopqrstuvwxyz'

# 带声调元音 → (字母, 声调号)；轻声（不带调号）= 5
TONE_MAP = {
    '\u0101': ('a', '1'), '\u00e1': ('a', '2'), '\u01ce': ('a', '3'), '\u00e0': ('a', '4'),
    '\u0113': ('e', '1'), '\u00e9': ('e', '2'), '\u011b': ('e', '3'), '\u00e8': ('e', '4'),
    '\u012b': ('i', '1'), '\u00ed': ('i', '2'), '\u01d0': ('i', '3'), '\u00ec': ('i', '4'),
    '\u014d': ('o', '1'), '\u00f3': ('o', '2'), '\u01d2': ('o', '3'), '\u00f2': ('o', '4'),
    '\u016b': ('u', '1'), '\u00fa': ('u', '2'), '\u01d4': ('u', '3'), '\u00f9': ('u', '4'),
    '\u01d6': ('v', '1'), '\u01d8': ('v', '2'), '\u01da': ('v', '3'), '\u01dc': ('v', '4'),
    '\u00fc': ('v', '5'),
    '\u0144': ('n', '2'), '\u0148': ('n', '3'), '\u01f9': ('n', '4'),
    '\u1e3f': ('m', '2'),
    '\u00ea': ('e', '5'),
}


def to_key(syl):
    """`bai2` 已是 ASCII 的直接用；`bai2` 之外的带调写法 → 字母 + 声调数字。"""
    letters = []
    tone = None
    for ch in syl:
        if ch in TONE_MAP:
            l, t = TONE_MAP[ch]
            letters.append(l)
            if tone is None:
                tone = t
        elif 'a' <= ch <= 'z':
            letters.append(ch)
        # 其余（非 ASCII 残留、大写等）直接丢
    s = ''.join(letters)
    if not s:
        return ''
    return s + (tone or '5')


def enc(i):
    s = ''
    for _ in range(WIDTH):
        s = B36[i % 36] + s
        i //= 36
    return s


RUST_TAIL = '''/// 一个汉字 → 带声调的拼音（`bai2` 这种）。表里没有的、以及基本区之外的返回 `None`。
///
/// 声调**必须保留**：真机 dump 的中文段顺序靠它才能复现
/// （白 `bai2` 排在 百 `bai3` 前面）。见 `audio_sort` 模块头注释。
pub fn han_pinyin(ch: char) -> Option<&'static str> {
    let cp = ch as u32;
    if cp < CJK_BASE || cp >= CJK_BASE + CJK_COUNT {
        return None;
    }
    let off = ((cp - CJK_BASE) as usize) * CJK_WIDTH;
    let bytes = CJK_INDEX.as_bytes();
    let mut n = 0usize;
    for k in 0..CJK_WIDTH {
        n = n * 36 + b36(*bytes.get(off + k)?)?;
    }
    if n >= SYLLABLES.len() {
        return None;
    }
    Some(SYLLABLES[n])
}

fn b36(b: u8) -> Option<usize> {
    match b {
        b\'0\'..=b\'9\' => Some((b - b\'0\') as usize),
        b\'a\'..=b\'z\' => Some((b - b\'a\') as usize + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_common_hanzi() {
        assert_eq!(han_pinyin('\u7231'), Some("ai4"));
        assert_eq!(han_pinyin('\u767d'), Some("bai2"));
        assert_eq!(han_pinyin('\u767e'), Some("bai3"));
        assert_eq!(han_pinyin('\u8d85'), Some("chao1"));
        assert_eq!(han_pinyin('\u81e3'), Some("chen2"));
        assert_eq!(han_pinyin('\u5927'), Some("da4"));
        assert_eq!(han_pinyin('\u5149'), Some("guang1"));
        assert_eq!(han_pinyin(\'A\'), None);
    }

    #[test]
    fn table_is_well_formed() {
        assert_eq!(CJK_INDEX.len(), (CJK_COUNT as usize) * CJK_WIDTH);
        assert!(SYLLABLES.len() > 200);
        // 全部音节都是「小写字母 + 一个 1..5 的声调数字」
        for s in SYLLABLES {
            let (body, tone) = s.split_at(s.len() - 1);
            assert!(!body.is_empty(), "{s}");
            assert!(body.bytes().all(|b| b.is_ascii_lowercase()), "{s}");
            assert!(matches!(tone, "1" | "2" | "3" | "4" | "5"), "{s}");
        }
    }
}
'''


def main():
    if not os.path.exists(RAW):
        print('missing source: %s' % RAW)
        return 1

    table = {}
    with io.open(RAW, encoding='utf-8') as fh:
        for line in fh:
            line = line.strip()
            if not line or line.startswith('#'):
                continue
            m = re.match(r'^U\+([0-9A-Fa-f]{4,6}):\s*([^#]+)', line)
            if not m:
                continue
            cp = int(m.group(1), 16)
            if not (LO <= cp < HI):
                continue
            syl = to_key(m.group(2).split(',')[0].strip())
            if syl:
                table[cp] = syl

    syllables = sorted(set(table.values()))
    idx = {s: i for i, s in enumerate(syllables)}
    if len(syllables) > 36 ** WIDTH:
        print('too many syllables: %d' % len(syllables))
        return 1

    chunks, cur = [], []
    for cp in range(LO, HI):
        cur.append(enc(idx[table[cp]]) if cp in table else 'z' * WIDTH)
        if len(cur) == 100:
            chunks.append(''.join(cur))
            cur = []
    if cur:
        chunks.append(''.join(cur))

    with io.open(OUT, 'w', encoding='utf-8', newline='\n') as fh:
        fh.write('// 本文件由 `tools/gen_pinyin_table.py` 生成 —— 不要手改。\n')
        fh.write('// 数据源：mozillazg/pinyin-data `pinyin.txt`（MIT，源自 Unihan kMandarin）。\n')
        fh.write('// 覆盖 U+%04X..U+%04X，共 %d 个码位；音节表 %d 项。\n' % (LO, HI - 1, HI - LO, len(syllables)))
        fh.write('// 每个码位 %d 位 base36 下标；"%s" = 数据源里没有这个字。\n\n' % (WIDTH, 'z' * WIDTH))
        fh.write('/// 音节表（小写字母 + 末尾一个声调数字，轻声 = 5）。\n')
        fh.write('pub static SYLLABLES: &[&str] = &[\n')
        for s in syllables:
            fh.write('    "%s",\n' % s)
        fh.write('];\n\n')
        fh.write('/// `U+%04X` 起每个码位的音节下标，%d 位 base36 一档。\n' % (LO, WIDTH))
        fh.write('static CJK_INDEX: &str = concat!(\n')
        for c in chunks:
            fh.write('    "%s",\n' % c)
        fh.write(');\n\n')
        fh.write('pub const CJK_BASE: u32 = 0x%04X;\n' % LO)
        fh.write('pub const CJK_COUNT: u32 = %d;\n' % (HI - LO))
        fh.write('pub const CJK_WIDTH: usize = %d;\n\n' % WIDTH)
        fh.write(RUST_TAIL)

    print('OK wrote %s (%d bytes, %d syllables)' % (os.path.abspath(OUT), os.path.getsize(OUT), len(syllables)))
    return 0


if __name__ == '__main__':
    sys.exit(main())
