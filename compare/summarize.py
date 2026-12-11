#!/usr/bin/env python3
"""M-compare 结果汇总：解析 /root/compare/results 的 raw TSV → markdown 表。

用法（远程或本地均可，需先 scp raw）：
  python3 summarize.py <results_dir>

输出：
  1) 写吞吐/存储/内存并排表（WRITE 行）
  2) 查询时延并排表（search 3 轮取中位，p50/p99 µs）
  3) count 对拍表（两侧 total 并排 + 是否一致）
"""

import os
import sys
from statistics import median

CASES = None  # 以 first-side 顺序为准


def read_rows(path):
    rows = []
    if not os.path.exists(path):
        return rows
    with open(path, encoding="utf-8", errors="replace") as f:
        for line in f:
            line = line.rstrip("\n")
            if not line:
                continue
            parts = line.split("\t")
            rows.append(parts)
    return rows


def search_median(results_dir, engine, ds):
    """3 轮 search p50/p99 取中位 → {case: (p50_med, p99_med)}."""
    rounds = []
    for r in (1, 2, 3):
        p = os.path.join(results_dir, f"{engine}-{ds}-search-r{r}.tsv")
        rounds.append({row[2]: (float(row[3]), float(row[4])) for row in read_rows(p) if row[0] == "Q"})
    if not any(rounds):
        return {}
    cases = rounds[0].keys()
    out = {}
    for c in cases:
        p50s = [rd[c][0] for rd in rounds if c in rd]
        p99s = [rd[c][1] for rd in rounds if c in rd]
        out[c] = (median(p50s), median(p99s))
    return out


def write_table(results_dir):
    print("### 写吞吐 / 存储 / peak RSS\n")
    print("| dataset | engine | docs/s | secs | bytes | bytes/doc | peak RSS MB |")
    print("|---|---|---|---|---|---|---|")
    for ds in ("en", "zh", "num"):
        for engine in ("ir", "sr"):
            for row in read_rows(os.path.join(results_dir, f"{engine}-{ds}-write.tsv")):
                if row[0] != "WRITE":
                    continue
                _, _, docs, secs, dps, bytes_, hwm = row
                print(f"| {ds} | {'iresearch' if engine=='ir' else 'scrutari'} | "
                      f"{float(dps):,.0f} | {float(secs):.2f} | {int(bytes_)/1048576:.1f} MB | "
                      f"{int(bytes_)/int(docs):.0f} | {float(hwm):.1f} |")


def search_table(results_dir):
    print("\n### 查询时延（3 轮取中位，µs；scrutari/iresearch 倍率 = ir/sr；probe_* 为诊断 case 不入性能表）\n")
    print("| dataset | case | ir p50 | ir p99 | sr p50 | sr p99 | ir/sr p50 |")
    print("|---|---|---|---|---|---|---|")
    for ds in ("en", "zh", "num"):
        irs = search_median(results_dir, "ir", ds)
        srs = search_median(results_dir, "sr", ds)
        for c in list(irs.keys()):
            if c.startswith("probe_"):
                continue
            ir_p50, ir_p99 = irs[c]
            sr_p50, sr_p99 = srs.get(c, (float("nan"), float("nan")))
            ratio = ir_p50 / sr_p50 if sr_p50 else float("nan")
            print(f"| {ds} | {c} | {ir_p50:,.0f} | {ir_p99:,.0f} | "
                  f"{sr_p50:,.0f} | {sr_p99:,.0f} | {ratio:.2f}x |")


def count_table(results_dir):
    print("\n### count 全量命中对拍\n")
    print("| dataset | case | iresearch | scrutari | 一致 |")
    print("|---|---|---|---|---|")
    for ds in ("en", "zh", "num"):
        irc = {r[2]: int(r[3]) for r in read_rows(os.path.join(results_dir, f"ir-{ds}-count.tsv")) if r[0] == "T"}
        src = {r[2]: int(r[3]) for r in read_rows(os.path.join(results_dir, f"sr-{ds}-count.tsv")) if r[0] == "T"}
        cases = list(dict.fromkeys(list(irc.keys()) + list(src.keys())))
        for c in cases:
            a, b = irc.get(c), src.get(c)
            ok = "✅" if a is not None and b is not None and a == b else "❌"
            print(f"| {ds} | {c} | {a if a is not None else '—'} | {b if b is not None else '—'} | {ok} |")


def main():
    d = sys.argv[1] if len(sys.argv) > 1 else "/root/compare/results"
    write_table(d)
    search_table(d)
    count_table(d)


if __name__ == "__main__":
    main()
