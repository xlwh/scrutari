# M2 编码微基准报告：postings doc-delta 块编码定案（设计决策 D3）

- 日期：2026-12-09/10
- 环境：Apple Silicon（aarch64-apple-darwin），rustc 1.99.0，`cargo test --release`
- 数据：128-doc 块的 doc id delta 序列，1<<16 值；dense（gap~1-3）/ sparse（gap~50）两组；
  200 iters + 3 warmup；decode 侧用 `black_box` 消费输出防死存储消除。
- 复现：`cargo test --release -p scrutari-bench -- --ignored --nocapture`
  （本环境沙箱会 SIGKILL `cargo run` 直接运行的业务二进制，测试二进制稳定，故基准以
  `#[ignore]` 测试承载。）

## 结果（ns/val，越小越好）

| codec | dense enc | dense dec | dense bits/val | sparse enc | sparse dec | sparse bits/val |
|---|---|---|---|---|---|---|
| varint(delta) | 0.87 | 1.13 | 8.00 | 0.50 | 0.73 | 8.00 |
| stream-vbyte(delta, Scalar) | 1.06 | 1.78 | 10.10 | 0.79 | 1.48 | 10.12 |
| **bitpacking(sorted delta, BitPacker4x)** | **0.11** | **0.29** | **3.06** | **0.10** | **0.25** | **6.06** |

## 结论（D3 定案）

1. **aarch64 上 bitpacking 三项全面胜出**：encode ~8×（vs varint）、decode ~3-4×，
   且体积最优（dense 3 bits/val：gap 1-3 → delta 1-3+base 位宽极小）。
   stream-vbyte 0.3.2 仅 Scalar 后端（无 aarch64 SIMD），控制字节开销使其在
   encode/decode/size 三项均劣于 varint，全面垫底。
2. **postings 块编码最终方案**：
   - 全块（128 docs）：doc 用 bitpacking `compress_sorted`（base=上一块末 doc），
     bits 前缀 1 字节；freqs 用 bitpacking `compress`（bits 前缀 1 字节）。
   - 尾块（<128 docs）与 .pos/.pay 流：varint（LEB128）。
   - stream-vbyte 保留为 tree 内参考 codec（common/svec，有测试），postings 不再使用；
     M7 若有 x86 SIMD 路径可复评。
3. 设计文档 §4 与 D3 行已同步更新（postings 布局从"stream-vbyte"改为
   "bitpacking 全块 + varint 尾块"）。

## 备注

- `bitpacking` crate 的 SIMD 后端（SSE3/AVX2）在本机 aarch64 不生效，走标量路径仍胜出；
  x86 目标机上差距预计进一步拉大（D6 fastfield 打包同源收益）。
- freq==1 隐式位（无 freq 数组块）保持不变——多数块无需 freq 数组，与 codec 选型正交。
