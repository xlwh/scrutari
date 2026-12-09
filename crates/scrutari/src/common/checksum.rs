//! Checksum（crc32c）。
//!
//! 文件尾部校验与 meta 完整性（设计文档 §4：文件尾 crc32c）。

/// 计算 crc32c 校验值。
pub fn crc32(bytes: &[u8]) -> u32 {
    crc32c::crc32c(bytes)
}

/// 增量续算 crc32c。
pub fn crc32_extend(prev: u32, bytes: &[u8]) -> u32 {
    crc32c::crc32c_append(prev, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_crc32_basic() {
        assert_eq!(crc32(b"123456789"), 0xE3069283);
        let a = crc32(b"1234");
        assert_eq!(crc32_extend(a, b"56789"), 0xE3069283);
    }

    #[test]
    fn test_crc32_empty() {
        assert_eq!(crc32(b""), 0);
    }
}
