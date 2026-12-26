//! Scrutari 基准与数据集生成。
//!
//! 本 crate 以 **`#[ignore]` 测试**形式承载基准（运行方式：
//! `cargo test --release -p scrutari-bench -- --ignored --nocapture`），
//! 避免本环境对 `cargo run` 直接运行业务二进制的 SIGKILL 问题。
//! 结论写入 docs/bench/*.md。

#[cfg(test)]
mod compare_bench;
/// 语料生成器与 JSONL 装载（非 test 模块：dump 工具与 bench 共用）。
pub mod corpus;
#[cfg(test)]
mod dump_corpus;
#[cfg(test)]
mod e2e_bench;
#[cfg(test)]
mod metrics;
#[cfg(test)]
mod system_bench;

#[cfg(test)]
mod codec_bench {
    use bitpacking::{BitPacker, BitPacker4x};

    /// 生成模拟 doc id 序列：n 个 doc，平均间隔 `gap`（±随机抖动）。
    fn gen_docs(n: usize, gap: u32, seed: &mut u64) -> Vec<u32> {
        let mut docs = Vec::with_capacity(n);
        let mut cur = 0u32;
        for _ in 0..n {
            *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let jitter = ((*seed >> 33) % 5) as u32;
            cur = cur.saturating_add(gap.saturating_sub(2).max(1) + jitter);
            docs.push(cur);
        }
        docs
    }

    fn bench_encode(name: &str, vals: &[u32], mut f: impl FnMut(&[u32], &mut Vec<u8>)) -> f64 {
        let mut out = Vec::with_capacity(vals.len() * 5 + 64);
        for _ in 0..3 {
            f(vals, &mut out);
        }
        let iters = 200;
        let start = std::time::Instant::now();
        for _ in 0..iters {
            f(vals, &mut out);
        }
        let ns_per_val = start.elapsed().as_secs_f64() * 1e9 / (iters as f64 * vals.len() as f64);
        let bits_per_val = out.len() as f64 * 8.0 / vals.len() as f64;
        println!("  {name:<26} encode {ns_per_val:>7.2} ns/val  {bits_per_val:>6.2} bits/val");
        ns_per_val
    }

    fn bench_decode(
        name: &str,
        enc: &[u8],
        n: usize,
        mut f: impl FnMut(&[u8], usize, &mut [u32]),
    ) -> f64 {
        let mut out = vec![0u32; n];
        for _ in 0..3 {
            f(enc, n, &mut out);
        }
        let iters = 200;
        let start = std::time::Instant::now();
        for _ in 0..iters {
            f(enc, n, &mut out);
        }
        // 防死存储消除：消费输出
        let sink = std::hint::black_box(out[n / 2]);
        let ns_per_val = start.elapsed().as_secs_f64() * 1e9 / (iters as f64 * n as f64);
        println!("  {name:<26} decode {ns_per_val:>7.2} ns/val (sink={sink})");
        ns_per_val
    }

    /// varint delta：base=0。
    fn encode_varint_delta(docs: &[u32], out: &mut Vec<u8>) {
        out.clear();
        let mut prev = 0u32;
        for &d in docs {
            scrutari::common::varint::encode_var_u32(out, d.wrapping_sub(prev));
            prev = d;
        }
    }

    fn decode_varint_delta(enc: &[u8], n: usize, out: &mut [u32]) {
        let mut prev = 0u32;
        let mut off = 0usize;
        for v in out.iter_mut().take(n) {
            let (delta, used) = scrutari::common::varint::decode_var_u32(enc, off);
            prev = prev.wrapping_add(delta);
            *v = prev;
            off += used;
        }
    }

    /// stream-vbyte delta：base=0，128 值分段。
    fn encode_sv_delta(docs: &[u32], out: &mut Vec<u8>) {
        out.clear();
        for chunk in docs.chunks(128) {
            scrutari::common::svec::encode_deltas_sorted(0, chunk, out);
        }
    }

    fn decode_sv_delta(enc: &[u8], n: usize, out: &mut [u32]) {
        let mut off = 0usize;
        let mut done = 0usize;
        while done < n {
            let cnt = 128.min(n - done);
            let base = if done == 0 { 0 } else { out[done - 1] };
            let used = scrutari::common::svec::decode_deltas_sorted(
                base,
                &enc[off..],
                cnt,
                &mut out[done..done + cnt],
            );
            off += used;
            done += cnt;
        }
    }

    /// bitpacking（BitPacker4x，sorted delta，128 块，块头 1 字节 bits）。
    fn encode_bp_delta(docs: &[u32], out: &mut Vec<u8>) {
        out.clear();
        let bp = BitPacker4x::new();
        let mut initial = 0u32;
        let mut buf = [0u8; 128 * 4];
        for chunk in docs.chunks(128) {
            if chunk.len() < 128 {
                break;
            }
            let bits = bp.num_bits_sorted(initial, chunk);
            let n = bp.compress_sorted(initial, chunk, &mut buf, bits);
            out.push(bits);
            out.extend_from_slice(&buf[..n]);
            initial = *chunk.last().unwrap();
        }
    }

    fn decode_bp_delta(enc: &[u8], n: usize, out: &mut [u32]) {
        let bp = BitPacker4x::new();
        let mut off = 0usize;
        let mut done = 0usize;
        let mut initial = 0u32;
        let mut chunk = [0u32; 128];
        while done + 128 <= n {
            let bits = enc[off];
            off += 1;
            let used = bp.decompress_sorted(initial, &enc[off..], &mut chunk, bits);
            off += used;
            out[done..done + 128].copy_from_slice(&chunk);
            initial = chunk[127];
            done += 128;
        }
    }

    /// M2 编码微基准：postings doc-delta 块（128 值）三种编码对比。
    #[test]
    #[ignore = "bench: run with --ignored"]
    fn codec_microbench() {
        eprintln!("@bench start"); // stderr 心跳
        println!("=== M2 codec microbench (128-doc blocks, doc deltas) ===");
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;

        for (label, gap) in [("dense (gap~1-3)", 2u32), ("sparse (gap~50)", 50)] {
            println!("\n-- {label} --");
            eprintln!("@gen {label}");
            let docs = gen_docs(1 << 16, gap, &mut seed);

            let mut enc = Vec::new();
            encode_varint_delta(&docs, &mut enc);
            eprintln!("@varint {label}");
            let ev = bench_encode("varint(delta)", &docs, encode_varint_delta);
            let dv = bench_decode("varint(delta)", &enc, docs.len(), decode_varint_delta);

            encode_sv_delta(&docs, &mut enc);
            eprintln!("@sv {label}");
            let es = bench_encode("stream-vbyte(delta)", &docs, encode_sv_delta);
            let ds = bench_decode("stream-vbyte(delta)", &enc, docs.len(), decode_sv_delta);

            encode_bp_delta(&docs, &mut enc);
            eprintln!("@bp {label}");
            let eb = bench_encode("bitpacking(delta)", &docs, encode_bp_delta);
            let db = bench_decode("bitpacking(delta)", &enc, docs.len(), decode_bp_delta);

            println!(
                "\n  summary {label}: enc varint={ev:.2} sv={es:.2} bp={eb:.2} | dec varint={dv:.2} sv={ds:.2} bp={db:.2} ns/val"
            );
            eprintln!("@done {label}");
        }
    }
}
