//! docs_mask 的 roaring bitmap 封装（设计决策 D8）。
//!
//! 对齐 iresearch docs_mask 语义：只存被删除文档的 doc id 集合。

use crate::error::{Result, ScrutariError};
use std::path::Path;

/// 删除文档位图类型别名。
pub type DocsMask = roaring::RoaringBitmap;

/// 序列化 roaring bitmap 到字节流。
pub fn mask_serialize(mask: &DocsMask) -> Vec<u8> {
    let mut buf = Vec::with_capacity(mask.serialized_size());
    mask.serialize_into(&mut buf)
        .expect("roaring serialize_into to Vec is infallible");
    buf
}

/// 从字节流反序列化 roaring bitmap。
pub fn mask_deserialize(path: &Path, bytes: &[u8]) -> Result<DocsMask> {
    DocsMask::deserialize_from(bytes).map_err(|e| ScrutariError::io(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mask_roundtrip() {
        let mut mask = DocsMask::new();
        mask.insert(0);
        mask.insert(100);
        mask.insert(1_000_000);
        let bytes = mask_serialize(&mask);
        let got = mask_deserialize(Path::new("test"), &bytes).unwrap();
        assert_eq!(got, mask);
    }

    #[test]
    fn test_mask_empty() {
        let mask = DocsMask::new();
        let bytes = mask_serialize(&mask);
        let got = mask_deserialize(Path::new("test"), &bytes).unwrap();
        assert!(got.is_empty());
    }

    #[test]
    fn test_mask_corrupted() {
        let bad = [0xff, 0x3d, 0x3c, 0x95];
        assert!(mask_deserialize(Path::new("bad"), &bad).is_err());
    }
}
