//! 语料 JSONL 导出（M-compare：两引擎同语料事实源）。
//!
//! 运行（本机生成后 scp 上机）：
//! `CORPUS_OUT=<dir> cargo test --release -p scrutari-bench dump_corpus -- --ignored --nocapture`
//! 输出 `<dir>/{en,zh,num}.jsonl`（各 10 万行，seed 与 bench 一致）。

use crate::corpus::{
    dump_en_jsonl, dump_num_jsonl, dump_zh_jsonl, gen_en_docs, gen_num_docs, gen_zh_docs,
};

const N: usize = 100_000;

#[test]
#[ignore = "corpus dump: CORPUS_OUT=<dir> cargo test --release -p scrutari-bench dump_corpus -- --ignored --nocapture"]
fn dump_corpus_jsonl() {
    let dir = std::env::var("CORPUS_OUT").unwrap_or_else(|_| "target/corpus".to_string());
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("create corpus dir");

    let en = gen_en_docs(N, 20261210);
    dump_en_jsonl(&en, &dir.join("en.jsonl")).expect("dump en");
    println!("[dump] en.jsonl  {} docs", en.len());

    let zh = gen_zh_docs(N, 20261211);
    dump_zh_jsonl(&zh, &dir.join("zh.jsonl")).expect("dump zh");
    println!("[dump] zh.jsonl  {} docs", zh.len());

    let num = gen_num_docs(N, 20261212);
    dump_num_jsonl(&num, &dir.join("num.jsonl")).expect("dump num");
    println!("[dump] num.jsonl {} docs", num.len());
}
