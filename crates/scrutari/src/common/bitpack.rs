//! 位打包封装（bitpacking crate，BitPacker4x，块长 128）。
//!
//! 用于 fastfields（doc values）稠密数值列的块级打包（设计决策 D6）。

use bitpacking::{BitPacker, BitPacker4x};

/// 位打包块长（BitPacker4x = 128）。
pub const BP_BLOCK_LEN: usize = BitPacker4x::BLOCK_LEN;

/// 计算块内最大位宽。
///
/// # Panics
/// `values` 长度不等于 [`BP_BLOCK_LEN`]。
pub fn block_num_bits(values: &[u32]) -> u8 {
    assert_eq!(
        values.len(),
        BP_BLOCK_LEN,
        "bitpacking requires a full block"
    );
    BitPacker4x::new().num_bits(values)
}

/// 计算有序块（相对 `initial` 做 delta）的最大位宽。
///
/// # Panics
/// `values` 长度不等于 [`BP_BLOCK_LEN`]。
pub fn block_num_bits_sorted(initial: u32, values: &[u32]) -> u8 {
    assert_eq!(
        values.len(),
        BP_BLOCK_LEN,
        "bitpacking requires a full block"
    );
    BitPacker4x::new().num_bits_sorted(initial, values)
}

/// 按指定位宽打包一整块，追加到 `out`。
///
/// 返回写入的字节数。
pub fn pack_block(bits: u8, values: &[u32], out: &mut Vec<u8>) -> usize {
    assert_eq!(values.len(), BP_BLOCK_LEN);
    let mut buf = [0u8; BP_BLOCK_LEN * 4];
    let n = BitPacker4x::new().compress(values, &mut buf, bits);
    out.extend_from_slice(&buf[..n]);
    n
}

/// 解包一整块。
///
/// 返回写入 `out` 的字节数消耗。
pub fn unpack_block(bits: u8, input: &[u8], out: &mut [u32]) -> usize {
    assert_eq!(out.len(), BP_BLOCK_LEN);

    BitPacker4x::new().decompress(input, out, bits)
}

/// 打包有序块的差分（`initial` 为块前基准），解包侧用 [`unpack_block_sorted`] 还原。
pub fn pack_block_sorted(bits: u8, initial: u32, values: &[u32], out: &mut Vec<u8>) -> usize {
    assert_eq!(values.len(), BP_BLOCK_LEN);
    let mut buf = [0u8; BP_BLOCK_LEN * 4];
    let n = BitPacker4x::new().compress_sorted(initial, values, &mut buf, bits);
    out.extend_from_slice(&buf[..n]);
    n
}

/// [`pack_block_sorted`] 的逆变换，`initial` 与打包时一致。
pub fn unpack_block_sorted(bits: u8, initial: u32, input: &[u8], out: &mut [u32]) -> usize {
    assert_eq!(out.len(), BP_BLOCK_LEN);
    BitPacker4x::new().decompress_sorted(initial, input, out, bits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn full_block(seed: u32, span: u32) -> Vec<u32> {
        (0..BP_BLOCK_LEN as u32)
            .map(|i| seed.wrapping_add(i * span))
            .collect()
    }

    #[test]
    fn test_pack_unpack_roundtrip() {
        let vals = full_block(7, 1000);
        let bits = block_num_bits(&vals);
        assert!(bits > 0);
        let mut enc = Vec::new();
        let n = pack_block(bits, &vals, &mut enc);
        assert_eq!(n, enc.len());
        let mut out = vec![0u32; BP_BLOCK_LEN];
        unpack_block(bits, &enc, &mut out);
        assert_eq!(out, vals);
    }

    #[test]
    fn test_pack_sorted_roundtrip() {
        let vals = full_block(1, 3);
        let bits = block_num_bits(&vals);
        let mut enc = Vec::new();
        pack_block_sorted(bits, 0, &vals, &mut enc);
        let mut out = vec![0u32; BP_BLOCK_LEN];
        unpack_block_sorted(bits, 0, &enc, &mut out);
        assert_eq!(out, vals);
    }

    proptest! {
        #[test]
        fn prop_roundtrip(vals in proptest::collection::vec(any::<u32>(), BP_BLOCK_LEN)) {
            let bits = block_num_bits(&vals);
            let mut enc = Vec::new();
            pack_block(bits, &vals, &mut enc);
            let mut out = vec![0u32; BP_BLOCK_LEN];
            unpack_block(bits, &enc, &mut out);
            prop_assert_eq!(out, vals);
        }

        #[test]
        fn prop_sorted_roundtrip(vals in proptest::collection::vec(any::<u32>(), BP_BLOCK_LEN)) {
            let mut vals = vals;
            vals.sort_unstable();
            let bits = block_num_bits(&vals);
            let mut enc = Vec::new();
            pack_block_sorted(bits, 0, &vals, &mut enc);
            let mut out = vec![0u32; BP_BLOCK_LEN];
            unpack_block_sorted(bits, 0, &enc, &mut out);
            prop_assert_eq!(out, vals);
        }
    }
}
