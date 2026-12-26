//! standard / text 分析器：对齐 iresearch text_token_stream（源码核对）。
//!
//! 语义：
//! 1. UAX#29 词边界切分，跳过"非词"段（无字母/数字字符的段，
//!    对齐 ICU UBRK_WORD_NONE 过滤；CJK 字符逐字成词，同 ICU 无词典模式）。
//! 2. 每个"词"段依次：NFC 归一 → case 转换 → accent=false 时
//!    `NFD → 去 NonspacingMark → NFC`（对齐 ICU transliterator
//!    "NFD; [:Nonspacing Mark:] Remove; NFC"）→ stopword 判断（处理后）→
//!    snowball 词干（可选）。
//! 3. offsets = 原输入 UTF-8 字节偏移；每个词 position 递增 1。
//!
//! 与 ICU 的已知差异记录在 docs/analysis-diff.md（locale 特例大小写等）。

use super::{Token, TokenStream};
use rust_stemmers::Stemmer;
use std::collections::HashSet;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

/// case 转换选项。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaseConvert {
    /// 小写（默认）。
    #[default]
    Lower,
    /// 原样。
    None,
    /// 大写。
    Upper,
}

/// standard/text 分析器配置（serde 字段对齐 iresearch text analyzer JSON）。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(default)]
pub struct StandardOptions {
    /// case 转换。
    pub case: CaseConvert,
    /// true = 保留变音符；false = 去除（NFD 去 NonspacingMark）。
    pub accent: bool,
    /// 是否启用 snowball 词干。
    pub stemming: bool,
    /// locale（用于选择词干语言；形如 "en"、"en_US"、"ru"）。
    pub locale: String,
    /// 停用词（与**处理后** term 逐字节比较，对齐 iresearch）。
    pub stopwords: Vec<String>,
}

fn default_locale() -> String {
    "C".into()
}

impl Default for StandardOptions {
    fn default() -> Self {
        StandardOptions {
            case: CaseConvert::Lower,
            accent: true,
            stemming: false,
            locale: default_locale(),
            stopwords: Vec::new(),
        }
    }
}

/// snowball 语言映射（locale language code → rust-stemmers Algorithm）。
fn stemmer_for_locale(lang: &str) -> Option<Stemmer> {
    use rust_stemmers::Algorithm;
    let algo = match lang.to_ascii_lowercase().as_str() {
        "ar" => Algorithm::Arabic,
        "da" => Algorithm::Danish,
        "nl" => Algorithm::Dutch,
        "en" => Algorithm::English,
        "fi" => Algorithm::Finnish,
        "fr" => Algorithm::French,
        "de" => Algorithm::German,
        "el" => Algorithm::Greek,
        "hu" => Algorithm::Hungarian,
        "it" => Algorithm::Italian,
        "no" => Algorithm::Norwegian,
        "pt" => Algorithm::Portuguese,
        "ro" => Algorithm::Romanian,
        "ru" => Algorithm::Russian,
        "es" => Algorithm::Spanish,
        "sv" => Algorithm::Swedish,
        "ta" => Algorithm::Tamil,
        "tr" => Algorithm::Turkish,
        _ => return None,
    };
    Some(Stemmer::create(algo))
}

/// standard（text）分析流。
pub struct StandardStream {
    opts: StandardOptions,
    stemmer: Option<Stemmer>,
    stopwords: HashSet<Vec<u8>>,
    text: String,
    /// 非 ASCII 路径的预切分段（复用容量）。
    segments: Vec<(usize, usize)>,
    /// ASCII 快路径：逐段惰性扫描游标（免 segments Vec + split_word_bounds）。
    ascii_mode: bool,
    byte_pos: usize,
    seg_idx: usize,
    position: u32,
    token: Token,
    word_buf: String,
}

impl StandardStream {
    /// 创建流； stemming=true 且 locale 无对应 snowball 语言时词干降级为 no-op
    ///（对齐 iresearch make_stemmer_ptr 失败 → 无词干）。
    pub fn new(opts: StandardOptions) -> Self {
        let lang = opts
            .locale
            .split(['_', '-', '@'])
            .next()
            .unwrap_or("c")
            .to_ascii_lowercase();
        let stemmer = if opts.stemming {
            stemmer_for_locale(&lang)
        } else {
            None
        };
        if opts.stemming && stemmer.is_none() {
            tracing::warn!(locale = %opts.locale, "no snowball stemmer for locale; stemming disabled");
        }
        let stopwords: HashSet<Vec<u8>> = opts
            .stopwords
            .iter()
            .map(|w| w.as_bytes().to_vec())
            .collect();
        StandardStream {
            opts,
            stemmer,
            stopwords,
            text: String::new(),
            segments: Vec::new(),
            ascii_mode: false,
            byte_pos: 0,
            seg_idx: 0,
            position: 0,
            token: Token::default(),
            word_buf: String::new(),
        }
    }

    /// P7：ASCII 词边界扫描（与 UAX#29 `split_word_bounds` + 含字母数字过滤
    /// 逐字节等价：ASCII 无 Extend/Format/ZWJ/Hebrew/Katakana/Regional 类别）。
    ///
    /// 核心规则：字母数字 `_` 相连（WB5/8/9/10/13a/13b）；mid 字符
    /// `.'` 在 字母-字母 / 数字-数字 之间连接（WB6/7/11/12），`:` 仅字母-字母，
    /// `,` `;` 仅数字-数字；返回下一个含字母数字的段（无则 None）。
    fn ascii_next_word(bytes: &[u8], pos: &mut usize) -> Option<(usize, usize)> {
        #[inline]
        fn is_letter(b: u8) -> bool {
            b.is_ascii_alphabetic()
        }
        #[inline]
        fn is_digit(b: u8) -> bool {
            b.is_ascii_digit()
        }
        #[inline]
        fn is_mid(b: u8) -> bool {
            matches!(b, b'.' | b'\'' | b':' | b',' | b';')
        }
        let n = bytes.len();
        let mut i = *pos;
        while i < n {
            let c = bytes[i];
            if is_mid(c) {
                // mid 不能作为段首（前一个字符已断开）→ 单字符成段被过滤
                i += 1;
                continue;
            }
            if !(c.is_ascii_alphanumeric() || c == b'_') {
                i += 1;
                continue;
            }
            let start = i;
            let mut end = i + 1;
            let mut has_alnum = c.is_ascii_alphanumeric();
            loop {
                if end >= n {
                    break;
                }
                let ch = bytes[end];
                if ch.is_ascii_alphanumeric() || ch == b'_' {
                    // 核心字符与 `_`（ExtendNumLet）相连（WB13a/13b）
                    end += 1;
                    if ch.is_ascii_alphanumeric() {
                        has_alnum = true;
                    }
                    continue;
                }
                // 尝试把 mid 与其右字符一起并入
                let right = if end + 1 < n { bytes[end + 1] } else { break };
                let left = bytes[end - 1];
                let join = match ch {
                    b'.' | b'\'' => {
                        (is_letter(left) && is_letter(right))
                            || (is_digit(left) && is_digit(right))
                    }
                    b':' => is_letter(left) && is_letter(right),
                    b',' | b';' => is_digit(left) && is_digit(right),
                    _ => false,
                };
                if join {
                    end += 2;
                    has_alnum = true;
                } else {
                    break;
                }
            }
            i = end;
            if has_alnum {
                *pos = i;
                return Some((start, end));
            }
        }
        *pos = i;
        None
    }

    /// 处理单段：NFC → case → accent → stopword 判断（返回 None 表示丢弃）。
    fn process_term(
        opts: &StandardOptions,
        stopwords: &HashSet<Vec<u8>>,
        seg: &str,
    ) -> Option<String> {
        // P3 原型：纯 ASCII 段快路径。ASCII 无组合字符 → NFC/去音标均为恒等；
        // Unicode to_lowercase/to_uppercase 对 ASCII 与 to_ascii_* 逐字节等价。
        if seg.is_ascii() {
            let word = match opts.case {
                CaseConvert::Lower => seg.to_ascii_lowercase(),
                CaseConvert::Upper => seg.to_ascii_uppercase(),
                CaseConvert::None => seg.to_string(),
            };
            if stopwords.contains(word.as_bytes()) {
                return None;
            }
            return Some(word);
        }
        let mut word: String = seg.nfc().collect();
        match opts.case {
            CaseConvert::Lower => word = word.to_lowercase(),
            CaseConvert::Upper => word = word.to_uppercase(),
            CaseConvert::None => {}
        }
        if !opts.accent {
            word = strip_nonspacing_marks(&word);
        }
        if stopwords.contains(word.as_bytes()) {
            return None;
        }
        Some(word)
    }
}

impl std::fmt::Debug for StandardStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StandardStream")
            .field("opts", &self.opts)
            .field("has_stemmer", &self.stemmer.is_some())
            .field("stopwords", &self.stopwords.len())
            .finish()
    }
}

/// NFD → 去 NonspacingMark → NFC（对齐 ICU "NFD; [:Nonspacing Mark:] Remove; NFC"）。
fn strip_nonspacing_marks(s: &str) -> String {
    use unicode_general_category::{get_general_category, GeneralCategory};
    s.nfd()
        .filter(|c| get_general_category(*c) != GeneralCategory::NonspacingMark)
        .collect::<String>()
        .nfc()
        .collect()
}

impl TokenStream for StandardStream {
    fn reset(&mut self, text: &[u8]) -> bool {
        // P7：复用 text 缓冲（免每字段每 doc 一次 String 分配与拷贝）
        self.text.clear();
        match std::str::from_utf8(text) {
            Ok(s) => self.text.push_str(s),
            Err(_) => self.text.push_str(&String::from_utf8_lossy(text)),
        }
        self.ascii_mode = self.text.is_ascii();
        self.seg_idx = 0;
        self.byte_pos = 0;
        self.position = 0;
        self.token.term.clear();
        if !self.ascii_mode {
            self.segments.clear();
            let base = self.text.as_ptr() as usize;
            for seg in self.text.split_word_bounds() {
                if seg.chars().any(char::is_alphanumeric) {
                    let start = seg.as_ptr() as usize - base;
                    self.segments.push((start, start + seg.len()));
                }
            }
        }
        true
    }

    fn next(&mut self) -> Option<&Token> {
        loop {
            let (start, end) = if self.ascii_mode {
                let mut bp = self.byte_pos;
                match Self::ascii_next_word(self.text.as_bytes(), &mut bp) {
                    Some(seg) => {
                        self.byte_pos = bp;
                        seg
                    }
                    None => {
                        self.byte_pos = bp;
                        return None;
                    }
                }
            } else {
                if self.seg_idx >= self.segments.len() {
                    return None;
                }
                let seg = self.segments[self.seg_idx];
                self.seg_idx += 1;
                seg
            };
            let seg = &self.text[start..end];
            // P7：ASCII 段直接小写写入复用缓冲（免 process_term 的 String 分配 +
            // Token 每次新建 Vec 的分配）；Unicode 段保持原处理。
            let term_slot = &mut self.token.term;
            term_slot.clear();
            if seg.is_ascii() {
                match self.opts.case {
                    CaseConvert::Lower => {
                        term_slot.reserve(seg.len());
                        for &b in seg.as_bytes() {
                            term_slot.push(b.to_ascii_lowercase());
                        }
                    }
                    CaseConvert::Upper => {
                        term_slot.reserve(seg.len());
                        for &b in seg.as_bytes() {
                            term_slot.push(b.to_ascii_uppercase());
                        }
                    }
                    CaseConvert::None => term_slot.extend_from_slice(seg.as_bytes()),
                }
                if !self.stopwords.is_empty() && self.stopwords.contains(term_slot.as_slice()) {
                    continue;
                }
            } else {
                let Some(word) = Self::process_term(&self.opts, &self.stopwords, seg) else {
                    continue;
                };
                term_slot.extend_from_slice(word.as_bytes());
            }
            if let Some(stemmer) = &self.stemmer {
                let s = std::str::from_utf8(term_slot).unwrap_or("");
                self.word_buf.clear();
                self.word_buf.push_str(&stemmer.stem(s));
                term_slot.clear();
                term_slot.extend_from_slice(self.word_buf.as_bytes());
            }
            self.token.position = self.position;
            self.token.start = start as u32;
            self.token.end = end as u32;
            self.token.inc = 1;
            self.position += 1;
            return Some(&self.token);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(opts: StandardOptions, text: &str) -> Vec<(String, u32, u32, u32)> {
        let mut s = StandardStream::new(opts);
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

    fn base() -> StandardOptions {
        StandardOptions::default()
    }

    /// P7：ASCII 快路径与 Unicode 分段路径逐 token 等价（含随机模糊测试）。
    #[test]
    fn test_ascii_fast_path_matches_unicode_segmentation() {
        use unicode_segmentation::UnicodeSegmentation;

        fn slow_tokens(s: &str) -> Vec<(String, u32, u32, u32)> {
            let mut st = StandardStream::new(base());
            st.reset(s.as_bytes());
            st.ascii_mode = false;
            st.segments.clear();
            let base_ptr = st.text.as_ptr() as usize;
            let segs: Vec<(usize, usize)> = st
                .text
                .split_word_bounds()
                .filter(|seg| seg.chars().any(char::is_alphanumeric))
                .map(|seg| {
                    let start = seg.as_ptr() as usize - base_ptr;
                    (start, start + seg.len())
                })
                .collect();
            st.segments = segs;
            st.seg_idx = 0;
            std::iter::from_fn(|| st.next().cloned())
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

        let cases = [
            "Hello, world! 12.34...done",
            "don't can't it's",
            "snake_case_name a_ _b ___",
            "1,000 1;2 1:2 a:b a,b a.b a.1 1.a a'b 1'2",
            "a.b.c a..b a.'b",
            "foo-bar/baz+qux=1",
            "UPPER lower MiXeD 123abc abc123 _1a1_",
            "   multiple   spaces\tand\ttabs\nnewline\r\ncrlf ",
            "a\u{0}b",
            "abc_def.ghi,jkl;mno:pqr",
        ];
        for s in cases {
            assert_eq!(tokens(base(), s), slow_tokens(s), "mismatch on {s:?}");
        }
        // 确定性伪随机 ASCII 串（含所有特殊 mid/分隔字符）模糊对拍
        const ALPHA: &[u8] =
            b"abzAZ09.'_:,; -/+!()\t\n\r";
        let mut state: u64 = 0x9e3779b97f4a7c15;
        let mut next_rand = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..3000 {
            let len = (next_rand() % 24) as usize;
            let mut s = String::new();
            for _ in 0..len {
                let b = ALPHA[(next_rand() % ALPHA.len() as u64) as usize];
                s.push(b as char);
            }
            assert_eq!(tokens(base(), &s), slow_tokens(&s), "mismatch on {s:?}");
        }
    }

    #[test]
    fn test_basic_english() {
        let got = tokens(base(), "The quick brown fox jumps over the lazy dog");
        let terms: Vec<String> = got.iter().map(|(t, ..)| t.clone()).collect();
        assert_eq!(
            terms,
            vec!["the", "quick", "brown", "fox", "jumps", "over", "the", "lazy", "dog"]
        );
        // positions 0..8，offsets 指向原文
        assert_eq!(got[0], ("the".into(), 0, 0, 3));
        assert_eq!(got[1], ("quick".into(), 1, 4, 9));
        assert_eq!(got.last().unwrap(), &("dog".into(), 8, 40, 43));
    }

    #[test]
    fn test_punctuation_and_numbers() {
        let got = tokens(base(), "Hello, world! 12.34...done");
        let terms: Vec<String> = got.iter().map(|(t, ..)| t.clone()).collect();
        assert_eq!(terms, vec!["hello", "world", "12.34", "done"]);
        // "12.34" 单词段（数字+点数字），offsets 覆盖原段
        assert_eq!(got[2], ("12.34".into(), 2, 14, 19));
    }

    #[test]
    fn test_case_convert_none_and_upper() {
        let mut o = base();
        o.case = CaseConvert::None;
        assert_eq!(tokens(o, "Hello")[0].0, "Hello");
        let mut o = base();
        o.case = CaseConvert::Upper;
        assert_eq!(tokens(o, "Hello")[0].0, "HELLO");
    }

    #[test]
    fn test_accent_stripping() {
        let mut o = base();
        o.accent = false;
        assert_eq!(tokens(o, "café")[0].0, "cafe");
        let mut o = base();
        o.accent = true;
        assert_eq!(tokens(o, "café")[0].0, "café");
    }

    #[test]
    fn test_stopwords_after_processing() {
        let mut o = base();
        o.stopwords = vec!["the".into(), "lazy".into()];
        let got = tokens(o, "The lazy dog");
        let terms: Vec<String> = got.iter().map(|(t, ..)| t.clone()).collect();
        assert_eq!(terms, vec!["dog"]);
        // 丢弃不占 position（对齐 iresearch：stopword 在发射前过滤）
        assert_eq!(got[0].1, 0);
    }

    #[test]
    fn test_stemming_english() {
        let mut o = base();
        o.stemming = true;
        o.locale = "en".into();
        let got = tokens(o, "jumps jumped jumping running quickly");
        let terms: Vec<String> = got.iter().map(|(t, ..)| t.clone()).collect();
        // rust-stemmers（snowball English）实际输出
        assert_eq!(terms, vec!["jump", "jump", "jump", "run", "quick"]);
    }

    #[test]
    fn test_nfc_normalization() {
        // NFC：组合形式与分解形式产生相同 term
        let composed = "caf\u{00e9}"; // é 预组合
        let decomposed = "cafe\u{0301}"; // e + U+0301
        let a = tokens(base(), composed)[0].0.clone();
        let b = tokens(base(), decomposed)[0].0.clone();
        assert_eq!(a, "café");
        assert_eq!(a, b);
    }

    #[test]
    fn test_offsets_multibyte() {
        // CJK 逐字成词（UAX#29，同 ICU 无词典模式），offsets 为字节
        let got = tokens(base(), "你好，世界");
        assert_eq!(
            got,
            vec![
                ("你".into(), 0, 0, 3),
                ("好".into(), 1, 3, 6),
                ("世".into(), 2, 9, 12),
                ("界".into(), 3, 12, 15),
            ]
        );
    }

    #[test]
    fn test_empty_and_reuse() {
        assert!(tokens(base(), "").is_empty());
        let mut s = StandardStream::new(base());
        assert!(s.reset(b"one two"));
        let mut a = Vec::new();
        while let Some(t) = s.next() {
            a.push(t.term.clone());
        }
        assert!(s.reset(b"three"));
        let mut b = Vec::new();
        while let Some(t) = s.next() {
            b.push(t.term.clone());
        }
        assert_eq!(a, vec![b"one".to_vec(), b"two".to_vec()]);
        assert_eq!(b, vec![b"three".to_vec()]);
    }
}
