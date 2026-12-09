//! 顺序保持字节编码（zvlong / zvfloat）。
//!
//! 编码后的字节做 memcmp 比较时，结果与原数值的数值比较完全一致。
//! 用于 range 查询的字节序对齐（对应 iresearch zvlong/zvfloat 语义）。

/// 有序 `i64` → 有序 8 字节（biased big-endian）。
pub fn encode_zvlong_be(v: i64) -> [u8; 8] {
    let u = (v as u64) ^ 0x8000_0000_0000_0000;
    u.to_be_bytes()
}

/// [`encode_zvlong_be`] 的逆变换。
pub fn decode_zvlong_be(bytes: [u8; 8]) -> i64 {
    let u = u64::from_be_bytes(bytes) ^ 0x8000_0000_0000_0000;
    u as i64
}

/// 有序 `f64` → 有序 8 字节（sortable IEEE754：正数翻符号位，负数全部取反）。
///
/// `-0.0` 归一化为 `0.0`（两者数值相等，字节序须一致）。
pub fn encode_zvfloat_be(f: f64) -> [u8; 8] {
    let bits = (f + 0.0).to_bits();
    let u = if bits >> 63 == 1 {
        !bits
    } else {
        bits | 0x8000_0000_0000_0000
    };
    u.to_be_bytes()
}

/// [`encode_zvfloat_be`] 的逆变换。
pub fn decode_zvfloat_be(bytes: [u8; 8]) -> f64 {
    let u = u64::from_be_bytes(bytes);
    let bits = if u >> 63 == 1 {
        u ^ 0x8000_0000_0000_0000
    } else {
        !u
    };
    f64::from_bits(bits)
}

/// 有序 `f32` → 有序 4 字节。`-0.0` 归一化为 `0.0`。
pub fn encode_zvfloat32_be(f: f32) -> [u8; 4] {
    let bits = (f + 0.0).to_bits();
    let u = if bits >> 31 == 1 {
        !bits
    } else {
        bits | 0x8000_0000
    };
    u.to_be_bytes()
}

/// [`encode_zvfloat32_be`] 的逆变换。
pub fn decode_zvfloat32_be(bytes: [u8; 4]) -> f32 {
    let u = u32::from_be_bytes(bytes);
    let bits = if u >> 31 == 1 { u ^ 0x8000_0000 } else { !u };
    f32::from_bits(bits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn test_zvlong_roundtrip_and_order() {
        let seq = [
            i64::MIN,
            i64::MIN + 1,
            -3,
            -2,
            -1,
            0,
            1,
            2,
            3,
            i64::MAX - 1,
            i64::MAX,
        ];
        let enc: Vec<[u8; 8]> = seq.iter().map(|&v| encode_zvlong_be(v)).collect();
        let mut sorted = enc.clone();
        sorted.sort();
        assert_eq!(enc, sorted, "byte order must follow numeric order");
        for (&v, e) in seq.iter().zip(&enc) {
            assert_eq!(decode_zvlong_be(*e), v);
        }
    }

    proptest! {
        #[test]
        fn prop_zvlong(v in any::<i64>()) {
            let e = encode_zvlong_be(v);
            prop_assert_eq!(decode_zvlong_be(e), v);
        }

        #[test]
        fn prop_zvlong_order(a in any::<i64>(), b in any::<i64>()) {
            prop_assert_eq!(encode_zvlong_be(a) < encode_zvlong_be(b), a < b);
            prop_assert_eq!(encode_zvlong_be(a) == encode_zvlong_be(b), a == b);
        }

        #[test]
        fn prop_zvfloat(f in any::<f64>().prop_filter("finite only", |f| f.is_finite())) {
            let e = encode_zvfloat_be(f);
            prop_assert_eq!(decode_zvfloat_be(e), f);
        }

        #[test]
        fn prop_zvfloat_order(a in any::<f64>().prop_filter("finite", |f| f.is_finite()),
                              b in any::<f64>().prop_filter("finite", |f| f.is_finite())) {
            prop_assert_eq!(encode_zvfloat_be(a) < encode_zvfloat_be(b), a < b);
            prop_assert_eq!(encode_zvfloat_be(a) == encode_zvfloat_be(b), a == b);
        }

        #[test]
        fn prop_zvfloat32(f in any::<f32>().prop_filter("finite", |f| f.is_finite())) {
            let e = encode_zvfloat32_be(f);
            prop_assert_eq!(decode_zvfloat32_be(e), f);
        }
    }
}
