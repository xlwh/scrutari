//! LEB128 varint 编解码（对齐 iresearch vint/vlong 语义）。
//!
//! u32 最长 5 字节、u64 最长 10 字节。

/// `u32` varint 的最大字节数。
pub const VAR_U32_MAX: usize = 5;
/// `u64` varint 的最大字节数。
pub const VAR_U64_MAX: usize = 10;

/// 计算 `u32` varint 编码长度。
pub fn var_u32_len(v: u32) -> usize {
    let bits = 32 - (v | 1).leading_zeros() as usize;
    bits.div_ceil(7)
}

/// 计算 `u64` varint 编码长度。
pub fn var_u64_len(v: u64) -> usize {
    let bits = 64 - (v | 1).leading_zeros() as usize;
    bits.div_ceil(7)
}

/// 将 `u32` 以 varint 写入 `buf`（追加），返回写入字节数。
pub fn encode_var_u32(buf: &mut Vec<u8>, v: u32) -> usize {
    let mut v = v;
    let mut n = 0;
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            buf.push(b);
            return n + 1;
        }
        buf.push(b | 0x80);
        n += 1;
    }
}

/// 将 `u64` 以 varint 写入 `buf`（追加），返回写入字节数。
pub fn encode_var_u64(buf: &mut Vec<u8>, v: u64) -> usize {
    let mut v = v;
    let mut n = 0;
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            buf.push(b);
            return n + 1;
        }
        buf.push(b | 0x80);
        n += 1;
    }
}

/// 从 `src[offset..]` 解码 `u32` varint，返回 `(值, 消耗字节数)`。
///
/// 非法编码（截断/超长）返回 `(0, 0)`，由上层决定如何报错。
pub fn decode_var_u32(src: &[u8], offset: usize) -> (u32, usize) {
    let mut v: u32 = 0;
    let mut shift = 0;
    let mut i = offset;
    loop {
        if i >= src.len() || shift >= 35 {
            return (0, 0);
        }
        let b = src[i];
        i += 1;
        v |= ((b & 0x7f) as u32) << shift;
        if b & 0x80 == 0 {
            return (v, i - offset);
        }
        shift += 7;
    }
}

/// 从 `src[offset..]` 解码 `u64` varint，返回 `(值, 消耗字节数)`。
pub fn decode_var_u64(src: &[u8], offset: usize) -> (u64, usize) {
    let mut v: u64 = 0;
    let mut shift = 0;
    let mut i = offset;
    loop {
        if i >= src.len() || shift >= 70 {
            return (0, 0);
        }
        let b = src[i];
        i += 1;
        v |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return (v, i - offset);
        }
        shift += 7;
    }
}

/// zigzag：有符号 → 无符号（小绝对值 → 小编码）。
pub fn zigzag_encode(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

/// `u32` 数组的 varint 切片编码（无 delta，追加到 `out`）。
pub fn encode_var_u32_slice(vals: &[u32], out: &mut Vec<u8>) {
    out.reserve(vals.len());
    for &v in vals {
        encode_var_u32(out, v);
    }
}

/// 解码 `count` 个 varint `u32`；返回消耗字节数（非法输入返回 usize::MAX）。
///
/// P12：单字节 varint 快路径（位置 delta 绝大多数 < 128），跳过函数调用与
/// 逐字节 shift 循环。
#[inline(always)]
pub fn decode_var_u32_slice(input: &[u8], count: usize, out: &mut [u32]) -> usize {
    let mut off = 0usize;
    let len = input.len();
    for slot in out.iter_mut().take(count) {
        if off >= len {
            return usize::MAX;
        }
        let b0 = input[off];
        if b0 < 0x80 {
            *slot = b0 as u32;
            off += 1;
            continue;
        }
        let (v, used) = decode_var_u32(input, off);
        if used == 0 {
            return usize::MAX;
        }
        *slot = v;
        off += used;
    }
    off
}

/// 跳过 `count` 个 varint `u32`（不写出解码值）；返回消耗字节数（非法输入返回 usize::MAX）。
///
/// P5：惰性 pos/pay 解码用——为下一块定位只需块长度，无需解码数值。
/// P12：单字节快路径（且强制内联——体积增大后 LLVM 不再内联到
/// decode_next_block，perf 实证 or2 出现 skip_var 独立帧 +1.2%）。
#[inline(always)]
pub fn skip_var_u32_slice(input: &[u8], count: usize) -> usize {
    let mut i = 0usize;
    let len = input.len();
    for _ in 0..count {
        if i >= len {
            return usize::MAX;
        }
        if input[i] < 0x80 {
            i += 1;
            continue;
        }
        let mut n = 0u8;
        loop {
            if i >= len || n >= 5 {
                return usize::MAX;
            }
            let b = input[i];
            i += 1;
            n += 1;
            if b & 0x80 == 0 {
                break;
            }
        }
    }
    i
}

/// zigzag 逆变换。
pub fn zigzag_decode(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn test_var_u32_len() {
        assert_eq!(var_u32_len(0), 1);
        assert_eq!(var_u32_len(127), 1);
        assert_eq!(var_u32_len(128), 2);
        assert_eq!(var_u32_len(u32::MAX), 5);
    }

    #[test]
    fn test_var_u64_len() {
        assert_eq!(var_u64_len(0), 1);
        assert_eq!(var_u64_len(u64::MAX), 10);
    }

    #[test]
    fn test_var_u32_roundtrip() {
        let mut buf = Vec::new();
        for v in [0u32, 1, 127, 128, 300, 16383, 16384, u32::MAX] {
            buf.clear();
            let n = encode_var_u32(&mut buf, v);
            assert_eq!(n, buf.len());
            assert_eq!(n, var_u32_len(v));
            let (got, used) = decode_var_u32(&buf, 0);
            assert_eq!(got, v);
            assert_eq!(used, n);
        }
    }

    #[test]
    fn test_var_u64_roundtrip() {
        let mut buf = Vec::new();
        for v in [0u64, 1, 1 << 20, u64::MAX] {
            buf.clear();
            let n = encode_var_u64(&mut buf, v);
            assert_eq!(n, var_u64_len(v));
            let (got, used) = decode_var_u64(&buf, 0);
            assert_eq!(got, v);
            assert_eq!(used, n);
        }
    }

    proptest! {
        #[test]
        fn prop_var_u32(v in any::<u32>()) {
            let mut buf = Vec::with_capacity(VAR_U32_MAX);
            let n = encode_var_u32(&mut buf, v);
            prop_assert_eq!(n, var_u32_len(v));
            let (got, used) = decode_var_u32(&buf, 0);
            prop_assert_eq!(got, v);
            prop_assert_eq!(used, n);
        }

        #[test]
        fn prop_var_u64(v in any::<u64>()) {
            let mut buf = Vec::with_capacity(VAR_U64_MAX);
            let n = encode_var_u64(&mut buf, v);
            prop_assert_eq!(n, var_u64_len(v));
            let (got, used) = decode_var_u64(&buf, 0);
            prop_assert_eq!(got, v);
            prop_assert_eq!(used, n);
        }

        #[test]
        fn prop_zigzag(v in any::<i64>()) {
            prop_assert_eq!(zigzag_decode(zigzag_encode(v)), v);
        }
    }

    #[test]
    fn test_zigzag_mapping() {
        // zigzag 保序语义：|v| 越小编码越小（用于 varint 效率，非数值序）。
        assert_eq!(zigzag_encode(0), 0);
        assert_eq!(zigzag_encode(-1), 1);
        assert_eq!(zigzag_encode(1), 2);
        assert_eq!(zigzag_encode(-2), 3);
        assert_eq!(zigzag_encode(2), 4);
        assert_eq!(zigzag_encode(i64::MAX), u64::MAX - 1);
        assert_eq!(zigzag_encode(i64::MIN), u64::MAX);
    }
}
