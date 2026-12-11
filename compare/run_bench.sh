#!/bin/bash
# M-compare 基准执行脚本（root@100.83.94.239）。
# 三数据集 × 两引擎：index（写吞吐/存储/内存）+ search×3 轮（p50/p99 取中位）
# + count（结果集对拍）。产物已存在且非空则跳过（断点续跑）。
# 用法: ./run_bench.sh [out_dir]（默认 /root/compare/results）
set -e
OUT=${1:-/root/compare/results}
IRB=/root/compare/ir-driver/build/ircompare
SR=/root/scrutari
mkdir -p "$OUT"

skip() { # file
  [ -s "$1" ]
}

run_ir() { # dataset
  local DS=$1
  local CORPUS=/root/corpus/$DS.jsonl
  if ! skip "$OUT/ir-$DS-write.tsv"; then
    echo "[run] iresearch $DS index $(date +%T)"
    rm -rf /tmp/ir-bench-$DS
    $IRB index dataset=$DS corpus=$CORPUS index=/tmp/ir-bench-$DS \
      > "$OUT/ir-$DS-write.tsv" 2> "$OUT/ir-$DS-write.log"
  fi
  for R in 1 2 3; do
    if ! skip "$OUT/ir-$DS-search-r$R.tsv"; then
      echo "[run] iresearch $DS search r$R $(date +%T)"
      $IRB search dataset=$DS index=/tmp/ir-bench-$DS iters=1000 \
        > "$OUT/ir-$DS-search-r$R.tsv" 2> "$OUT/ir-$DS-search.log"
    fi
  done
  if ! skip "$OUT/ir-$DS-count.tsv"; then
    echo "[run] iresearch $DS count $(date +%T)"
    $IRB count dataset=$DS index=/tmp/ir-bench-$DS \
      > "$OUT/ir-$DS-count.tsv" 2> "$OUT/ir-$DS-count.log"
  fi
}

run_sr() { # dataset
  local DS=$1
  local CORPUS=/root/corpus/$DS.jsonl
  export COMPARE_DATASET=$DS COMPARE_CORPUS=$CORPUS \
         COMPARE_INDEX=/tmp/sr-bench-$DS COMPARE_ITERS=1000 \
         COMPARE_WARMUP=10 COMPARE_TOPK=10 COMPARE_COMMIT_EVERY=20000 \
         COMPARE_DIR=mmap
  if ! skip "$OUT/sr-$DS-write.tsv"; then
    echo "[run] scrutari $DS index $(date +%T)"
    rm -rf /tmp/sr-bench-$DS
    (cd "$SR" && COMPARE_MODE=index cargo test --release -p scrutari-bench \
      --all-features compare_bench -- --ignored --nocapture) \
      > "$OUT/sr-$DS-write.tsv" 2> "$OUT/sr-$DS-write.log"
  fi
  for R in 1 2 3; do
    if ! skip "$OUT/sr-$DS-search-r$R.tsv"; then
      echo "[run] scrutari $DS search r$R $(date +%T)"
      (cd "$SR" && COMPARE_MODE=search cargo test --release -p scrutari-bench \
        --all-features compare_bench -- --ignored --nocapture) \
        > "$OUT/sr-$DS-search-r$R.tsv" 2> "$OUT/sr-$DS-search.log"
    fi
  done
  if ! skip "$OUT/sr-$DS-count.tsv"; then
    echo "[run] scrutari $DS count $(date +%T)"
    (cd "$SR" && COMPARE_MODE=count cargo test --release -p scrutari-bench \
      --all-features compare_bench -- --ignored --nocapture) \
      > "$OUT/sr-$DS-count.tsv" 2> "$OUT/sr-$DS-count.log"
  fi
}

for DS in en zh num; do
  run_ir $DS
  run_sr $DS
done
echo "[run] ALL DONE $(date +%T)"
