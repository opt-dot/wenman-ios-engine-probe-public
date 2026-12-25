"""看看维基数据能为我们书库里的标题提供什么（别名 / 各语言名 / 外部编号）。"""
import json
import subprocess
import urllib.parse

PROXY = "http://127.0.0.1:7892"
UA = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/131.0.0.0 Safari/537.36"


def get(url):
    out = subprocess.run(
        ["curl", "-s", "-x", PROXY, "--max-time", "30", "-A", UA, url],
        capture_output=True,
    )
    try:
        return json.loads(out.stdout.decode("utf-8", errors="ignore"))
    except Exception:
        return None


def search(term, lang="zh"):
    url = (
        "https://www.wikidata.org/w/api.php?action=wbsearchentities&format=json"
        f"&language={lang}&uselang={lang}&limit=3&search={urllib.parse.quote(term)}"
    )
    data = get(url) or {}
    return [(item["id"], item.get("label"), item.get("description", "")[:40]) for item in data.get("search", [])]


def entity(qid):
    url = (
        "https://www.wikidata.org/w/api.php?action=wbgetentities&format=json"
        f"&ids={qid}&props=labels|aliases|claims&languages=zh|zh-hans|zh-hant|ja|en"
    )
    data = get(url) or {}
    return (data.get("entities") or {}).get(qid)


TITLES = ["全职猎人", "一人之下", "写给你的呐喊之歌", "楓與鈴", "没落贵族瑠璃川椿", "彼女フェイス"]

for title in TITLES:
    print(f"\n===== {title} =====")
    hits = search(title)
    if not hits:
        print("  维基数据无结果")
        continue
    for qid, label, desc in hits[:2]:
        e = entity(qid)
        if not e:
            print(f"  {qid} {label} (取不到详情)")
            continue
        labels = {k: v["value"] for k, v in (e.get("labels") or {}).items()}
        aliases = {k: [a["value"] for a in v] for k, v in (e.get("aliases") or {}).items()}
        claims = e.get("claims") or {}
        print(f"  {qid} | 标签={labels}")
        if aliases:
            print(f"        别名={{k: v[:3] for k, v in aliases.items()}}")
        ids = sorted(claims.keys())
        print(f"        属性 {len(ids)} 个: {' '.join(ids[:24])}")
