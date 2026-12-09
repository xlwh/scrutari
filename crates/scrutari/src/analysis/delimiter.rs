//! delimiter 分析器：按分隔符切分（对齐 iresearch delimited_token_stream）。
//!
//! 语义（源码核对）：空段也发射（"a,,b" → a / "" / b）；
//! 首 token start=0，后续 start = prev_end + delim_len；每个 token position 递增 1。

use super::{Token, TokenStream};

/// 分隔符切分流。
#[derive(Debug)]
pub struct DelimiterStream {
    delim: Vec<u8>,
    data: Vec<u8>,
    cursor: usize,
    prev_end: i64,
    position: u32,
    token: Token,
}

impl DelimiterStream {
    /// 创建带分隔符的流。
    ///
    /// # Panics
    /// `delimiter` 为空（iresearch 语义：空分隔符 = 整串一个 token，此处禁止）。
    pub fn new(delimiter: Vec<u8>) -> Self {
        assert!(!delimiter.is_empty(), "delimiter must not be empty");
        DelimiterStream {
            delim: delimiter,
            data: Vec::new(),
            cursor: 0,
            prev_end: 0,
            position: 0,
            token: Token::default(),
        }
    }

    fn find_delim(&self) -> usize {
        if self.data.is_empty() || self.cursor >= self.data.len() {
            return self.data.len();
        }
        let hay = &self.data[self.cursor..];
        memchr_like(&self.delim, hay)
            .map(|p| p + self.cursor)
            .unwrap_or(self.data.len())
    }
}

/// 简单字节序列查找（M1 用朴素实现；热点后续可换 memchr crate）。
fn memchr_like(needle: &[u8], hay: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

impl TokenStream for DelimiterStream {
    fn reset(&mut self, text: &[u8]) -> bool {
        self.data.clear();
        self.data.extend_from_slice(text);
        self.cursor = 0;
        self.prev_end = 0i64 - self.delim.len() as i64; // 对齐 iresearch 回绕初始化
        self.position = 0;
        true
    }

    fn next(&mut self) -> Option<&Token> {
        if self.cursor > self.data.len() {
            return None;
        }
        let delim_end = self.find_delim();
        let part = &self.data[self.cursor..delim_end];
        let start = (self.prev_end + self.delim.len() as i64) as u32;
        let end = start + part.len() as u32;
        self.token = Token {
            term: part.to_vec(),
            position: self.position,
            start,
            end,
            inc: 1,
        };
        self.position += 1;
        self.prev_end = end as i64;
        self.cursor = if delim_end + self.delim.len() > self.data.len() {
            self.data.len() + 1
        } else {
            delim_end + self.delim.len()
        };
        Some(&self.token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(delim: &str, text: &str) -> Vec<(String, u32, u32, u32)> {
        let mut s = DelimiterStream::new(delim.as_bytes().to_vec());
        assert!(s.reset(text.as_bytes()));
        std::iter::from_fn(|| s.next().cloned())
            .map(|t| {
                (
                    String::from_utf8(t.term).unwrap(),
                    t.position,
                    t.start,
                    t.end,
                )
            })
            .collect()
    }

    #[test]
    fn test_delimiter_basic() {
        let got = tokens("|", "foo|bar|baz");
        assert_eq!(
            got,
            vec![
                ("foo".into(), 0, 0, 3),
                ("bar".into(), 1, 4, 7),
                ("baz".into(), 2, 8, 11),
            ]
        );
    }

    #[test]
    fn test_delimiter_empty_parts() {
        // 对齐 iresearch：空段也发射
        let got = tokens(",", "a,,b");
        assert_eq!(
            got,
            vec![
                ("a".into(), 0, 0, 1),
                ("".into(), 1, 2, 2),
                ("b".into(), 2, 3, 4)
            ]
        );
    }

    #[test]
    fn test_delimiter_no_delim_and_tail() {
        let got = tokens(",", "abc");
        assert_eq!(got, vec![("abc".into(), 0, 0, 3)]);
        let got = tokens(",", "a,");
        assert_eq!(got, vec![("a".into(), 0, 0, 1), ("".into(), 1, 2, 2)]);
    }

    #[test]
    fn test_delimiter_multibyte() {
        let got = tokens("::", "a::b::");
        assert_eq!(
            got,
            vec![
                ("a".into(), 0, 0, 1),
                ("b".into(), 1, 3, 4),
                ("".into(), 2, 6, 6)
            ]
        );
    }

    #[test]
    fn test_delimiter_reuse() {
        let mut s = DelimiterStream::new(b",".to_vec());
        assert!(s.reset(b"x,y"));
        let mut out = Vec::new();
        while let Some(t) = s.next() {
            out.push(t.term.clone());
        }
        assert!(s.reset(b"1,2,3"));
        let mut out2 = Vec::new();
        while let Some(t) = s.next() {
            out2.push(t.term.clone());
        }
        assert_eq!(out, vec![b"x".to_vec(), b"y".to_vec()]);
        assert_eq!(out2, vec![b"1".to_vec(), b"2".to_vec(), b"3".to_vec()]);
    }
}
