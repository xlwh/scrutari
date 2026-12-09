//! ngram 分析器（对齐 iresearch 独立 ngram_token_stream，源码核对）。
//!
//! 语义：
//! - 对**整个输入**做滑窗（不先分词）：UTF8 模式按字符推进、Binary 模式按字节推进；
//!   min/max gram 以"字符"（UTF8）或"字节"（Binary）计。
//! - 每个窗口位置的 ngram：长度从 min_gram 增长到 max_gram（或到输入末尾），
//!   窗口首 token position 前进 1，同窗口其余 ngram 共享同一 position。
//! - preserve_original=true：当窗口 ngram 覆盖整个输入（且窗口起点为 0）时，
//!   改为发射"原文"token（带 marker 时按 start→end 顺序拆成两次发射）。
//! - start_marker 只加在 offset.start==0 的 ngram 上；end_marker 只加在
//!   结束于输入末尾的 ngram 上。
//! - offsets 一律为原输入字节偏移；容忍截断的 UTF-8（尾字节残缺按 1 字节符号处理）。

use super::{Token, TokenStream};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmitOriginal {
    None,
    WithoutMarkers,
    WithStartMarker,
    WithEndMarker,
}

/// ngram 配置（serde 字段名对齐 iresearch JSON 参数）。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(default)]
pub struct NgramOptions {
    /// 最小 gram（字符数或字节数）。
    pub min_gram: usize,
    /// 最大 gram（字符数或字节数）。
    pub max_gram: usize,
    /// 是否发射原始整串。
    pub preserve_original: bool,
    /// true = Binary（按字节）；false = UTF8（按字符）。
    pub binary: bool,
    /// start marker（加在最前 ngram 前）。
    #[serde(default)]
    pub start_marker: String,
    /// end marker（加在最后 ngram 后）。
    #[serde(default)]
    pub end_marker: String,
}

impl Default for NgramOptions {
    fn default() -> Self {
        NgramOptions {
            min_gram: 1,
            max_gram: 2,
            preserve_original: false,
            binary: false,
            start_marker: String::new(),
            end_marker: String::new(),
        }
    }
}

/// ngram 流。
#[derive(Debug)]
pub struct NgramStream {
    opts: NgramOptions,
    start_marker: Vec<u8>,
    end_marker: Vec<u8>,
    data: Vec<u8>,
    begin: usize,
    ngram_end: usize,
    offset_start: u32,
    length: usize,
    next_inc: u32,
    emit_original: EmitOriginal,
    /// 之前所有已发射 token 的 inc 之和 − 1（position = pos_acc + 自身 inc）。
    pos_acc: i64,
    token: Token,
    marked_buf: Vec<u8>,
}

impl NgramStream {
    /// 创建 ngram 流；min_gram 必须非 0，min_gram ≤ max_gram。
    pub fn new(opts: NgramOptions) -> Result<Self, crate::error::ScrutariError> {
        if opts.min_gram == 0 {
            return Err(crate::error::ScrutariError::InvalidArgument(
                "min_gram must be > 0".into(),
            ));
        }
        if opts.min_gram > opts.max_gram {
            return Err(crate::error::ScrutariError::InvalidArgument(
                "min_gram must be <= max_gram".into(),
            ));
        }
        Ok(NgramStream {
            start_marker: opts.start_marker.as_bytes().to_vec(),
            end_marker: opts.end_marker.as_bytes().to_vec(),
            opts,
            data: Vec::new(),
            begin: 0,
            ngram_end: 0,
            offset_start: 0,
            length: 0,
            next_inc: 0,
            emit_original: EmitOriginal::None,
            pos_acc: -1,
            token: Token::default(),
            marked_buf: Vec::new(),
        })
    }

    /// 推进一个"符号"（UTF8=一个字符，Binary=一个字节），返回新位置。
    fn next_symbol(&self, it: usize) -> Option<usize> {
        if it >= self.data.len() {
            return None;
        }
        if self.opts.binary {
            return Some(it + 1);
        }
        // UTF8：按前导字节取字符长度；非法/孤立续字节按 1 处理（对齐 iresearch utf8_utils::Next）
        let b = self.data[it];
        let len = if b < 0xC0 {
            1
        } else if b < 0xE0 {
            2
        } else if b < 0xF0 {
            3
        } else if b < 0xF8 {
            4
        } else {
            1
        };
        Some((it + len).min(self.data.len()))
    }

    fn emit_original_token(&mut self) {
        let term = match self.emit_original {
            EmitOriginal::WithoutMarkers => self.data.clone(),
            EmitOriginal::WithStartMarker => {
                self.marked_buf.clear();
                self.marked_buf.extend_from_slice(&self.start_marker);
                self.marked_buf.extend_from_slice(&self.data[..]);
                self.marked_buf.clone()
            }
            EmitOriginal::WithEndMarker => {
                self.marked_buf.clear();
                self.marked_buf.extend_from_slice(&self.data[..]);
                self.marked_buf.extend_from_slice(&self.end_marker);
                self.marked_buf.clone()
            }
            EmitOriginal::None => return,
        };
        let inc = self.next_inc;
        self.pos_acc += inc as i64;
        self.token = Token {
            term,
            position: self.pos_acc as u32,
            start: 0,
            end: self.data.len() as u32,
            inc,
        };
        self.emit_original = EmitOriginal::None;
        self.next_inc = 0;
    }
}

impl TokenStream for NgramStream {
    fn reset(&mut self, text: &[u8]) -> bool {
        self.data.clear();
        self.data.extend_from_slice(text);
        self.begin = 0;
        self.ngram_end = 0;
        self.offset_start = 0;
        self.length = 0;
        self.next_inc = 1;
        self.pos_acc = -1;
        self.emit_original = if self.opts.preserve_original {
            if !self.start_marker.is_empty() {
                EmitOriginal::WithStartMarker
            } else if !self.end_marker.is_empty() {
                EmitOriginal::WithEndMarker
            } else {
                EmitOriginal::WithoutMarkers
            }
        } else {
            EmitOriginal::None
        };
        true
    }

    fn next(&mut self) -> Option<&Token> {
        while self.begin < self.data.len() {
            let extended = if self.length < self.opts.max_gram {
                self.next_symbol(self.ngram_end)
            } else {
                None
            };
            if let Some(new_end) = extended {
                self.ngram_end = new_end;
                self.length += 1;
                if self.length >= self.opts.min_gram {
                    let ngram_len = self.ngram_end - self.begin;
                    let covers_all = self.offset_start == 0 && ngram_len == self.data.len();
                    if self.emit_original != EmitOriginal::None && covers_all {
                        // ngram 覆盖整个输入 → 走 emit_original 路径
                        self.emit_original_token();
                        return Some(&self.token);
                    }
                    // 普通 ngram 发射（含 marker 边界规则）
                    let plain_term = (self.offset_start != 0 || self.start_marker.is_empty())
                        && (self.end_marker.is_empty() || self.ngram_end != self.data.len());
                    let term = if plain_term {
                        self.data[self.begin..self.ngram_end].to_vec()
                    } else if self.offset_start == 0 && !self.start_marker.is_empty() {
                        self.marked_buf.clear();
                        self.marked_buf.extend_from_slice(&self.start_marker);
                        self.marked_buf
                            .extend_from_slice(&self.data[self.begin..self.ngram_end]);
                        if ngram_len == self.data.len() && !self.end_marker.is_empty() {
                            // 该 ngram 即整串且带 end marker：下次发射补 end marker 版本
                            self.emit_original = EmitOriginal::WithEndMarker;
                        }
                        self.marked_buf.clone()
                    } else {
                        self.marked_buf.clear();
                        self.marked_buf
                            .extend_from_slice(&self.data[self.begin..self.ngram_end]);
                        self.marked_buf.extend_from_slice(&self.end_marker);
                        self.marked_buf.clone()
                    };
                    let inc = self.next_inc;
                    self.pos_acc += inc as i64;
                    self.token = Token {
                        term,
                        position: self.pos_acc as u32,
                        start: self.offset_start,
                        end: self.offset_start + ngram_len as u32,
                        inc,
                    };
                    self.next_inc = 0;
                    return Some(&self.token);
                }
            } else if self.emit_original == EmitOriginal::None {
                // 窗口耗尽 → 移动窗口起点
                let Some(new_begin) = self.next_symbol(self.begin) else {
                    return None; // 流结束
                };
                self.begin = new_begin;
                self.next_inc = 1;
                self.length = 0;
                self.ngram_end = self.begin;
                self.offset_start = self.begin as u32;
            } else {
                // 还有未发射的 original（拆分的 start/end marker 版本）
                self.emit_original_token();
                return Some(&self.token);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(opts: NgramOptions, text: &[u8]) -> Vec<(String, u32, u32, u32)> {
        let mut s = NgramStream::new(opts).unwrap();
        assert!(s.reset(text));
        std::iter::from_fn(|| s.next().cloned())
            .map(|t| {
                (
                    String::from_utf8_lossy(&t.term).into_owned(),
                    t.position,
                    t.start,
                    t.end,
                )
            })
            .collect()
    }

    fn utf8(min: usize, max: usize, preserve: bool) -> NgramOptions {
        NgramOptions {
            min_gram: min,
            max_gram: max,
            preserve_original: preserve,
            ..Default::default()
        }
    }

    #[test]
    fn test_1gram_utf8_golden() {
        // 对齐 iresearch ngram_token_stream_test "1-gram" 金样（多字节字符）
        let data = "a\u{00A2}b\u{00A3}c\u{00A4}d\u{00A5}";
        let got = tokens(utf8(1, 1, false), data.as_bytes());
        let expect = vec![
            ("a".to_string(), 0, 0, 1),
            ("\u{00A2}".to_string(), 1, 1, 3),
            ("b".to_string(), 2, 3, 4),
            ("\u{00A3}".to_string(), 3, 4, 6),
            ("c".to_string(), 4, 6, 7),
            ("\u{00A4}".to_string(), 5, 7, 9),
            ("d".to_string(), 6, 9, 10),
            ("\u{00A5}".to_string(), 7, 10, 12),
        ];
        assert_eq!(got, expect);
    }

    #[test]
    fn test_1gram_truncated_utf8() {
        // 截断 UTF-8 尾字节（按字节截，String::pop 弹字符）→ 最后 token 为残缺首字节 0xC2
        //（对齐 iresearch 金样；term 为原始字节，非法 UTF-8 不做替换）
        let mut bytes = "a\u{00A2}b\u{00A3}c\u{00A4}d\u{00A5}".as_bytes().to_vec();
        bytes.pop();
        let mut s = NgramStream::new(utf8(1, 1, false)).unwrap();
        assert!(s.reset(&bytes));
        let mut got: Vec<(Vec<u8>, u32, u32, u32)> = Vec::new();
        while let Some(t) = s.next() {
            got.push((t.term.clone(), t.position, t.start, t.end));
        }
        assert_eq!(got.len(), 8);
        let last = &got[7];
        assert_eq!(&last.0, &[0xC2u8]);
        assert_eq!((last.2, last.3), (10, 11));
        // 前 7 个为完整字符 token
        assert_eq!(got[0].0, b"a".to_vec());
        assert_eq!(got[1].0, b"\xc2\xa2".to_vec());
    }

    #[test]
    fn test_2gram_utf8_golden() {
        // 对齐 iresearch "2-gram" 金样
        let data = "a\u{00A2}b\u{00A3}c\u{00A4}d\u{00A5}";
        let got = tokens(utf8(2, 2, false), data.as_bytes());
        let expect = vec![
            ("a\u{00A2}".to_string(), 0, 0, 3),
            ("\u{00A2}b".to_string(), 1, 1, 4),
            ("b\u{00A3}".to_string(), 2, 3, 6),
            ("\u{00A3}c".to_string(), 3, 4, 7),
            ("c\u{00A4}".to_string(), 4, 6, 9),
            ("\u{00A4}d".to_string(), 5, 7, 10),
            ("d\u{00A5}".to_string(), 6, 9, 12),
        ];
        assert_eq!(got, expect);
    }

    #[test]
    fn test_min1_max2_positions() {
        // 同窗口 ngram 共享 position，新窗口 position+1
        let got = tokens(utf8(1, 2, false), b"ab");
        assert_eq!(
            got,
            vec![
                ("a".to_string(), 0, 0, 1),
                ("ab".to_string(), 0, 0, 2),
                ("b".to_string(), 1, 1, 2),
            ]
        );
    }

    #[test]
    fn test_preserve_original() {
        let got = tokens(utf8(2, 3, true), b"abcd");
        // window0: "ab","abc"(pos0)；窗口移动前 pending original 发射 "abcd"(pos0)；
        // window1: "bc","bcd"(pos1)；window2: "cd"(pos2)
        assert_eq!(
            got,
            vec![
                ("ab".to_string(), 0, 0, 2),
                ("abc".to_string(), 0, 0, 3),
                ("abcd".to_string(), 0, 0, 4),
                ("bc".to_string(), 1, 1, 3),
                ("bcd".to_string(), 1, 1, 4),
                ("cd".to_string(), 2, 2, 4),
            ]
        );
    }

    #[test]
    fn test_preserve_original_covers_all() {
        // ngram 长度恰好等于整串 → 走 emit_original
        let got = tokens(utf8(3, 3, true), b"abc");
        assert_eq!(got, vec![("abc".to_string(), 0, 0, 3)]);
    }

    #[test]
    fn test_markers() {
        let opts = NgramOptions {
            start_marker: "<".into(),
            end_marker: ">".into(),
            min_gram: 1,
            max_gram: 1,
            preserve_original: true,
            ..Default::default()
        };
        let got = tokens(opts, b"ab");
        // window0: ngram "a" 在 offset.start==0 且带 start_marker → "<a"；
        // 窗口移动前 pending original 发射："<ab"（inc=0，同 position）；
        // window1: ngram "b" 结束于输入末尾 → "b>"
        assert_eq!(
            got,
            vec![
                ("<a".to_string(), 0, 0, 1),
                ("<ab".to_string(), 0, 0, 2),
                ("b>".to_string(), 1, 1, 2),
            ]
        );
    }

    #[test]
    fn test_preserve_original_window_move_emission() {
        // min1max1 preserve：original 在首个窗口移动点发射（inc=0，与窗口0共享 position）
        let got = tokens(utf8(1, 1, true), b"ab");
        assert_eq!(
            got,
            vec![
                ("a".to_string(), 0, 0, 1),
                ("ab".to_string(), 0, 0, 2),
                ("b".to_string(), 1, 1, 2),
            ]
        );
    }

    #[test]
    fn test_binary_mode() {
        let opts = NgramOptions {
            min_gram: 2,
            max_gram: 2,
            binary: true,
            ..Default::default()
        };
        let got = tokens(opts, b"abcd");
        assert_eq!(
            got,
            vec![
                ("ab".to_string(), 0, 0, 2),
                ("bc".to_string(), 1, 1, 3),
                ("cd".to_string(), 2, 2, 4),
            ]
        );
    }

    #[test]
    fn test_empty_input() {
        let got = tokens(utf8(1, 2, false), b"");
        assert!(got.is_empty());
    }

    #[test]
    fn test_invalid_options() {
        assert!(NgramStream::new(NgramOptions {
            min_gram: 0,
            ..Default::default()
        })
        .is_err());
        assert!(NgramStream::new(NgramOptions {
            min_gram: 3,
            max_gram: 2,
            ..Default::default()
        })
        .is_err());
    }
}
