//! raw 分析器：整个输入作为单个 token（对应 iresearch easy Keyword 语义）。

use super::{Token, TokenStream};

/// 整输入单 token 流。
#[derive(Debug, Default)]
pub struct RawStream {
    token: Token,
    text: Vec<u8>,
    emitted: bool,
}

impl RawStream {
    /// 创建空流（须先 `reset`）。
    pub fn new() -> Self {
        Self::default()
    }
}

impl TokenStream for RawStream {
    fn reset(&mut self, text: &[u8]) -> bool {
        self.text.clear();
        self.text.extend_from_slice(text);
        self.emitted = false;
        true
    }

    fn next(&mut self) -> Option<&Token> {
        if self.emitted {
            return None;
        }
        self.emitted = true;
        self.token = Token {
            term: self.text.clone(),
            position: 0,
            start: 0,
            end: self.text.len() as u32,
            inc: 1,
        };
        Some(&self.token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(text: &[u8]) -> Vec<Token> {
        let mut s = RawStream::new();
        assert!(s.reset(text));
        std::iter::from_fn(|| s.next().cloned()).collect()
    }

    #[test]
    fn test_raw_single_token() {
        assert_eq!(
            tokens(b"hello world"),
            vec![Token {
                term: b"hello world".to_vec(),
                position: 0,
                start: 0,
                end: 11,
                inc: 1
            }]
        );
        assert_eq!(
            tokens(b""),
            vec![Token {
                term: vec![],
                position: 0,
                start: 0,
                end: 0,
                inc: 1
            }]
        );
    }

    #[test]
    fn test_raw_reuse() {
        let mut s = RawStream::new();
        assert!(s.reset(b"abc"));
        assert!(s.next().is_some());
        assert!(s.next().is_none());
        assert!(s.reset(b"xy"));
        let t = s.next().unwrap();
        assert_eq!(t.term, b"xy");
    }
}
