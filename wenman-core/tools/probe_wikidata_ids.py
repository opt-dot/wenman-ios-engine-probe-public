"""看看维基数据上的外部编号具体有哪些（对"用编号精确检索"有没有用）。"""
import json
import subprocess

PROXY = "http://127.0.0.1:7892"
UA = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/131.0.0.0 Safari/537.36"

# 常见的外部 ID 属性 -> 含义（我们关心的几个源）
KNOWN = {
    "P4086": "MyAnimeList anime",
    "P4087": "MyAnimeList manga",
    "P11459": "MyAnimeList magazine?",
    "P8731": "AniList",
    "P1985": "Anime News Network (manga)",
    "P1984": "Anime News Network (anime)",
    "P5731": "Bangumi 人物",
    "P5732": "Bangumi subject?",
    "P5737": "Bangumi 角色",
    "P11644": "Bangumi subject (?)",
    "P6262": "Fandom wiki",
    "P8885": "MangaDex?",
    "P10314": "MangaDex?",
    "P12462": "Comic Vine?",
    "P3589": "ISBN-13?",
    "P212": "ISBN-13",
    "P957": "ISBN-10",
    "P1279": "日本国立国会图书馆 ID",
}


def get(url):
    out = subprocess.run(
        ["curl", "-s", "-x", PROXY, "--max-time", "30", "-A", UA, url],
        capture_output=True,
    )
    try:
        return json.loads(out.stdout.decode("utf-8", errors="ignore"))
    except Exception:
        return None


for qid, name in [("Q696071", "全职猎人"), ("Q25338402", "一人之下")]:
    url = (
        "https://www.wikidata.org/w/api.php?action=wbgetentities&format=json"
        f"&ids={qid}&props=labels|aliases|claims&languages=zh|ja|en"
    )
    e = ((get(url) or {}).get("entities") or {}).get(qid) or {}
    print(f"\n===== {name} ({qid}) =====")
    labels = {k: v["value"] for k, v in (e.get("labels") or {}).items()}
    print("  标签:", labels)
    for lang, items in (e.get("aliases") or {}).items():
        print(f"  别名[{lang}]:", [a["value"] for a in items][:6])
    print("  可用编号:")
    for pid, claims in (e.get("claims") or {}).items():
        if pid not in KNOWN:
            continue
        for claim in claims[:1]:
            value = (claim.get("mainsnak") or {}).get("datavalue", {}).get("value")
            print(f"    {pid} ({KNOWN[pid]}) = {value}")
