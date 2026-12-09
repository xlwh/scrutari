//! Stream VByte 块编解码封装。
//!
//! postings 块（doc id / freq / 位置 delta）的候选编码（设计决策 D3）。
//! stream-vbyte 0.3.2 在 aarch64 上无 SIMD 后端，当前使用 Scalar；
//! M2 编码微基准将对比 varint / stream-vbyte / bitpacking 后最终定案。

use stream_vbyte::{decode, encode, Scalar};

/// 编码 `u32` 数组为 stream-vbyte 字节流。
///
/// 返回编码后的字节（含控制字节与数据字节）。
pub fn encode_u32(vals: &[u32]) -> Vec<u8> {
    let mut out = vec![0u8; vals.len() * 5 + 16];
    let n = encode::<Scalar>(vals, &mut out);
    out.truncate(n);
    out
}

/// 解码 stream-vbyte 字节流中的 `count` 个 `u32` 到 `out`。
///
/// 返回消耗的输入字节数。底层要求输出缓冲至少 4 元素，小数组走临时缓冲。
///
/// # Panics
/// `out` 长度小于 `count` 时 panic。
pub fn decode_u32(input: &[u8], count: usize, out: &mut [u32]) -> usize {
    assert!(out.len() >= count, "output buffer too small");
    if count < 4 {
        let mut tmp = [0u32; 4];
        let used = decode::<Scalar>(input, count, &mut tmp);
        out[..count].copy_from_slice(&tmp[..count]);
        return used;
    }
    decode::<Scalar>(input, count, out)
}

/// 对有序（非严格递增）`u32` 数组做差分后再 stream-vbyte 编码。
///
/// `base` 为锚定基准：`delta[0] = sorted[0] - base`。调用方在解码侧传同一 `base`
///（postings 场景下为块前 doc id）。返回编码字节流。
pub fn encode_deltas_sorted(base: u32, sorted: &[u32], out: &mut Vec<u8>) {
    let mut prev = base;
    let mut buf = vec![0u32; sorted.len()];
    for (dst, &v) in buf.iter_mut().zip(sorted) {
        *dst = v.wrapping_sub(prev);
        prev = v;
    }
    let enc = encode_u32(&buf);
    out.extend_from_slice(&enc);
}

/// [`encode_deltas_sorted`] 的逆变换：解码并从 `base` 还原绝对值。
///
/// 返回消耗的输入字节数。
pub fn decode_deltas_sorted(base: u32, input: &[u8], count: usize, out: &mut [u32]) -> usize {
    let mut tmp = vec![0u32; count.max(4)];
    let consumed = decode::<Scalar>(input, count, &mut tmp);
    let mut prev = base;
    for (dst, &d) in out.iter_mut().zip(tmp.iter().take(count)) {
        *dst = prev.wrapping_add(d);
        prev = *dst;
    }
    consumed
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn test_u32_roundtrip() {
        let vals: Vec<u32> = [0, 1, 2, 300, 1 << 20, u32::MAX].to_vec();
        let enc = encode_u32(&vals);
        assert!(!enc.is_empty());
        let mut out = vec![0u32; vals.len()];
        let used = decode_u32(&enc, vals.len(), &mut out);
        assert_eq!(used, enc.len());
        assert_eq!(out, vals);
    }

    #[test]
    fn test_deltas_roundtrip() {
        let sorted = vec![3u32, 7, 8, 200, 5000];
        let mut enc = Vec::new();
        encode_deltas_sorted(sorted[0], &sorted, &mut enc);
        let mut out = vec![0u32; sorted.len()];
        let used = decode_deltas_sorted(sorted[0], &enc, sorted.len(), &mut out);
        assert_eq!(used, enc.len());
        assert_eq!(out, sorted);
    }

    proptest! {
        #[test]
        fn prop_u32(vals in proptest::collection::vec(any::<u32>(), 0..=2000)) {
            let enc = encode_u32(&vals);
            let mut out = vec![0u32; vals.len()];
            if !vals.is_empty() {
                let used = decode_u32(&enc, vals.len(), &mut out);
                prop_assert_eq!(used, enc.len());
            }
            prop_assert_eq!(out, vals);
        }

        #[test]
        fn prop_deltas(vals in proptest::collection::vec(any::<u32>(), 1..=2000)) {
            let mut sorted = vals;
            sorted.sort_unstable();
            let first = sorted[0];
            let mut enc = Vec::new();
            encode_deltas_sorted(first, &sorted, &mut enc);
            let mut out = vec![0u32; sorted.len()];
            let used = decode_deltas_sorted(first, &enc, sorted.len(), &mut out);
            prop_assert_eq!(used, enc.len());
            prop_assert_eq!(out, sorted);
        }
    }
}
