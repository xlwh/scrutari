//! 查询自动机：通配符（NFA 位集状态机）/ 前缀 / 编辑距离（fuzzy）/ 正则。
//!
//! 全部实现 `fst::Automaton`，直接在 term FST 上流式求交（设计决策 D15）；
//! regex 由 regex-automata dense DFA 承载（M9）。

/// 通配符自动机：`*`（任意字节序列，含空）与 `?`（恰好一字节），其余字面匹配。
///
/// 状态 = u64 位集（激活的 pattern 位置；pattern ≤ 64 字节）。
#[derive(Debug, Clone)]
pub struct WildcardAutomaton {
    pattern: Vec<u8>,
    /// 有 `*` 时需要 epsilon 闭包传播。
    has_star: bool,
}

impl WildcardAutomaton {
    /// 构造；pattern 超过 64 字节时返回 None（退化为精确/前缀由调用方处理）。
    pub fn new(pattern: &[u8]) -> Option<Self> {
        if pattern.len() > 64 {
            return None;
        }
        Some(WildcardAutomaton {
            pattern: pattern.to_vec(),
            has_star: pattern.contains(&b'*'),
        })
    }
}

/// 通配符状态：激活位置位集。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WildcardState(u64);

impl WildcardState {
    fn start(pattern: &[u8]) -> Self {
        let mut s = 1u64; // 位置 0 激活
        if !pattern.is_empty() && pattern[0] == b'*' {
            s |= 2; // '*' 可匹配空 → 位置 1 亦激活
        }
        WildcardState(s)
    }

    fn epsilon_closure(pattern: &[u8], mut s: u64) -> u64 {
        if !pattern.contains(&b'*') {
            return s;
        }
        loop {
            let mut next = s;
            for (p, &pc) in pattern.iter().enumerate() {
                if s & (1u64 << p) != 0 && pc == b'*' {
                    next |= 1u64 << (p + 1);
                }
            }
            if next == s {
                return s;
            }
            s = next;
        }
    }
}

impl fst::Automaton for WildcardAutomaton {
    type State = WildcardState;

    fn start(&self) -> Self::State {
        WildcardState::start(&self.pattern)
    }

    fn is_match(&self, state: &Self::State) -> bool {
        state.0 & (1u64 << self.pattern.len()) != 0
    }

    fn can_match(&self, state: &Self::State) -> bool {
        state.0 != 0
    }

    fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
        let mut next = 0u64;
        for (p, &pc) in self.pattern.iter().enumerate() {
            if state.0 & (1u64 << p) == 0 {
                continue;
            }
            match pc {
                b'*' => next |= 1u64 << p, // '*' 吞掉该字节
                b'?' => next |= 1u64 << (p + 1),
                c if c == byte => next |= 1u64 << (p + 1),
                _ => {}
            }
        }
        let _ = self.has_star;
        WildcardState(WildcardState::epsilon_closure(&self.pattern, next))
    }
}

/// 前缀自动机（状态 = 已匹配前缀长度；u16::MAX = 死态）。
#[derive(Debug, Clone)]
pub struct PrefixAutomaton {
    prefix: Vec<u8>,
}

impl fst::Automaton for PrefixAutomaton {
    type State = u16;

    fn start(&self) -> Self::State {
        0
    }

    fn is_match(&self, state: &Self::State) -> bool {
        let s = *state as usize;
        // 死态 u16::MAX 不得视为匹配（fst::Streamer 在键尾只看 is_match）。
        s != u16::MAX as usize && s >= self.prefix.len()
    }

    fn can_match(&self, state: &Self::State) -> bool {
        *state != u16::MAX
    }

    fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
        let i = *state as usize;
        if i >= self.prefix.len() {
            return *state; // 已越过前缀，永真
        }
        if self.prefix[i] == byte {
            (i + 1) as u16
        } else {
            u16::MAX
        }
    }
}

/// 前缀自动机构造。
pub fn prefix_automaton(prefix: &[u8]) -> PrefixAutomaton {
    PrefixAutomaton {
        prefix: prefix.to_vec(),
    }
}

/// fuzzy 自动机（编辑距离 DFA；池化 builder 由调用方持有）。
pub struct FuzzyAutomaton {
    dfa: levenshtein_automata::DFA,
}

impl FuzzyAutomaton {
    /// 构造编辑距离 ≤ `max_edits` 的自动机（1 或 2；transposition 关闭，
    /// 对齐 iresearch by_edit_distance 的 Levenshtein 语义）。
    pub fn new(term: &str, max_edits: u8) -> Self {
        let builder = match max_edits {
            0 | 1 => levenshtein_automata::LevenshteinAutomatonBuilder::new(1, false),
            _ => levenshtein_automata::LevenshteinAutomatonBuilder::new(2, false),
        };
        FuzzyAutomaton {
            dfa: builder.build_dfa(term),
        }
    }
}

impl fst::Automaton for FuzzyAutomaton {
    type State = <levenshtein_automata::DFA as fst::Automaton>::State;

    fn start(&self) -> Self::State {
        fst::Automaton::start(&self.dfa)
    }

    fn is_match(&self, state: &Self::State) -> bool {
        fst::Automaton::is_match(&self.dfa, state)
    }

    fn can_match(&self, state: &Self::State) -> bool {
        fst::Automaton::can_match(&self.dfa, state)
    }

    fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
        fst::Automaton::accept(&self.dfa, state, byte)
    }
}

/// 正则自动机（M9）：regex-automata dense DFA 适配 `fst::Automaton`。
///
/// 语义：**全 term 匹配**——模式须匹配整个 term（等价首尾隐式锚定，
/// 对齐 wildcard）。实现要点：
/// - 起始态取 **anchored** start（模式必须从 term 首字节起匹配；
///   anchored 起始态在构造期解析一次，fst 的 `start()` 直接返回）；
/// - fst 仅在完整 key 末尾调 `is_match`，此时补一次 EOI 转移再判
///   match（dense DFA 匹配延迟一字节；同时使 `$` 尾锚语义正确）；
/// - quit 态（如 Unicode `\b` 词边界启发）与 dead 态同视为"不可继续"
///   剪枝——含 `\b` 的模式在 FST 流式遍历下可能漏配，建议避免。
pub struct RegexAutomaton {
    regex: regex_automata::dfa::regex::Regex,
    /// anchored（term 首字节起匹配）起始态（构造期解析一次）。
    start: regex_automata::util::primitives::StateID,
}

impl RegexAutomaton {
    /// 编译 pattern 并解析 anchored 起始态；编译/起始态失败返回 Err。
    pub fn new(pattern: &str) -> Result<Self, String> {
        use regex_automata::dfa::Automaton as _;
        let regex =
            regex_automata::dfa::regex::Regex::new(pattern).map_err(|e| format!("regex: {e}"))?;
        let cfg =
            regex_automata::util::start::Config::new().anchored(regex_automata::Anchored::Yes);
        let start = regex
            .forward()
            .start_state(&cfg)
            .map_err(|e| format!("regex start state: {e}"))?;
        Ok(RegexAutomaton { regex, start })
    }
}

impl fst::Automaton for RegexAutomaton {
    type State = regex_automata::util::primitives::StateID;

    fn start(&self) -> Self::State {
        self.start
    }

    fn is_match(&self, state: &Self::State) -> bool {
        use regex_automata::dfa::Automaton as _;
        let dfa = self.regex.forward();
        let eoi = dfa.next_eoi_state(*state);
        dfa.is_match_state(eoi)
    }

    fn can_match(&self, state: &Self::State) -> bool {
        use regex_automata::dfa::Automaton as _;
        let dfa = self.regex.forward();
        !dfa.is_dead_state(*state) && !dfa.is_quit_state(*state)
    }

    fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
        use regex_automata::dfa::Automaton as _;
        self.regex.forward().next_state(*state, byte)
    }
}
