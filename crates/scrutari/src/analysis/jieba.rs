//! jieba 中文分词（feature `chinese`，对齐 iresearch extension/analysis jieba_token_stream）。
//!
//! 语义：
//! - `jieba-rs` cut_for_search（hmm=true）：每个词先发 2-gram 子词（仅词典命中），
//!   再发 3-gram 子词（仅词典命中），最后发全词——发射顺序与 cppjieba 一致。
//! - offsets：所有产出均为原句连续子切片，按指针差取原文字节偏移
//!   （对齐 iresearch sort_word_by_offset 后的 offset 语义）。
//! - position 每 token 递增 1；不过滤空白 token（对齐 cppjieba 输出）。

use super::{Token, TokenStream};
use std::sync::{Arc, OnceLock};

static JIEBA: OnceLock<Arc<jieba_rs::Jieba>> = OnceLock::new();

fn jieba_instance() -> Arc<jieba_rs::Jieba> {
    JIEBA
        .get_or_init(|| Arc::new(jieba_rs::Jieba::new()))
        .clone()
}

/// jieba 分词流（全进程共享词典实例）。
#[derive(Debug)]
pub struct JiebaStream {
    tokens: Vec<Token>,
    idx: usize,
}

impl JiebaStream {
    /// 创建流（词典进程级共享，首次调用加载）。
    pub fn new() -> Self {
        JiebaStream {
            tokens: Vec::new(),
            idx: 0,
        }
    }
}

impl Default for JiebaStream {
    fn default() -> Self {
        Self::new()
    }
}

impl TokenStream for JiebaStream {
    fn reset(&mut self, text: &[u8]) -> bool {
        let text_str = String::from_utf8_lossy(text);
        let base = text_str.as_ptr() as usize;
        let words = jieba_instance().cut_for_search(&text_str, true);
        self.tokens.clear();
        self.idx = 0;
        for (i, w) in words.iter().enumerate() {
            let start = w.as_ptr() as usize - base;
            self.tokens.push(Token {
                term: w.as_bytes().to_vec(),
                position: i as u32,
                start: start as u32,
                end: (start + w.len()) as u32,
                inc: 1,
            });
        }
        true
    }

    fn next(&mut self) -> Option<&Token> {
        let t = self.tokens.get(self.idx)?;
        self.idx += 1;
        Some(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(text: &str) -> Vec<(String, u32, u32, u32)> {
        let mut s = JiebaStream::new();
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
    fn test_jieba_search_mode_offsets() {
        let got = tokens("南京市长江大桥");
        // CutForSearch：子词（词典命中）+ 全词，发射按子词→全词
        let terms: Vec<&str> = got.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(
            terms,
            vec!["南京", "京市", "南京市", "长江", "大桥", "长江大桥"]
        );
        // offsets 与原文字节位置一致
        assert_eq!(got[0], ("南京".into(), 0, 0, 6));
        assert_eq!(got[2], ("南京市".into(), 2, 0, 9));
        assert_eq!(got[5], ("长江大桥".into(), 5, 9, 21));
    }

    #[test]
    fn test_jieba_offsets_cover_input() {
        let got = tokens("北京奥运会开幕");
        for (term, _, s, e) in &got {
            assert!(!term.is_empty());
            assert!(*e > *s);
            assert!(*e <= "北京奥运会开幕".len() as u32);
        }
    }

    #[test]
    fn test_jieba_positions_sequential() {
        let got = tokens("小明硕士毕业于中国科学院计算所");
        for (i, &(_, pos, _, _)) in got.iter().enumerate() {
            assert_eq!(pos, i as u32);
        }
    }
}
