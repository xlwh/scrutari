//! 基准数据集生成器（确定性，seed 可复现）。
//!
//! - EN：Zipf 词表合成语料（~80 词/文档）
//! - ZH：中文句子池组合（jieba 分词路径）
//! - numeric：数值混合字段（Number/Double/Boolean/Keyword）

/// xorshift64*（确定性伪随机）。
pub struct Rng(u64);

impl Rng {
    /// 新建（seed=0 视为 1）。
    pub fn new(seed: u64) -> Self {
        Rng(seed.max(1))
    }

    /// 下一个 64 位随机数。
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545F4914F6CDD1D)
    }

    /// [0, n) 均匀整数。
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    /// (0, 1] 均匀浮点。
    pub fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// EN 高频英文词表（Zipf 采样池，按频率降序；1..50 位为功能词，>
/// 50 位为内容词）。
pub const EN_VOCAB: &[&str] = &[
    "the",
    "of",
    "and",
    "to",
    "in",
    "is",
    "that",
    "it",
    "for",
    "as",
    "with",
    "was",
    "on",
    "are",
    "by",
    "this",
    "be",
    "from",
    "or",
    "an",
    "which",
    "one",
    "had",
    "not",
    "but",
    "what",
    "all",
    "were",
    "when",
    "we",
    "there",
    "can",
    "been",
    "more",
    "if",
    "will",
    "would",
    "about",
    "their",
    "other",
    "new",
    "some",
    "could",
    "time",
    "these",
    "two",
    "may",
    "then",
    "do",
    "first",
    "any",
    "my",
    "now",
    "such",
    "like",
    "our",
    "over",
    "man",
    "me",
    "even",
    "most",
    "made",
    "after",
    "also",
    "did",
    "many",
    "before",
    "must",
    "through",
    "years",
    "where",
    "much",
    "your",
    "way",
    "well",
    "down",
    "should",
    "because",
    "each",
    "just",
    "those",
    "people",
    "how",
    "too",
    "little",
    "state",
    "good",
    "very",
    "make",
    "world",
    "still",
    "own",
    "see",
    "men",
    "work",
    "long",
    "get",
    "here",
    "between",
    "both",
    "life",
    "being",
    "under",
    "never",
    "day",
    "same",
    "another",
    "know",
    "while",
    "last",
    "might",
    "us",
    "great",
    "old",
    "year",
    "off",
    "come",
    "since",
    "against",
    "go",
    "came",
    "right",
    "used",
    "take",
    "three",
    "fox",
    "dog",
    "quick",
    "brown",
    "jumps",
    "lazy",
    "forest",
    "river",
    "mountain",
    "ocean",
    "city",
    "night",
    "morning",
    "autumn",
    "winter",
    "summer",
    "spring",
    "golden",
    "silver",
    "silent",
    "bright",
    "dark",
    "storm",
    "calm",
    "wind",
    "stone",
    "wooden",
    "iron",
    "copper",
    "amber",
    "violet",
    "crimson",
    "azure",
    "jade",
    "pearl",
    "castle",
    "garden",
    "bridge",
    "tunnel",
    "harbor",
    "market",
    "village",
    "valley",
    "meadow",
    "canyon",
    "island",
    "desert",
    "jungle",
    "tundra",
    "glacier",
    "volcano",
    "waterfall",
    "prairie",
    "hunt",
    "gather",
    "build",
    "write",
    "read",
    "speak",
    "listen",
    "travel",
    "explore",
    "discover",
    "journey",
    "voyage",
    "quest",
    "search",
    "seek",
    "find",
    "lose",
    "win",
    "fail",
    "succeed",
    "climb",
    "swim",
    "fly",
    "run",
    "walk",
    "rest",
    "sleep",
    "wake",
    "dream",
    "wonder",
];

/// 离散 Zipf CDF 表（pmf ∝ k^-1.07，rank 1 = 最高频；构建一次）。
fn zipf_cdf() -> &'static [f64] {
    use std::sync::OnceLock;
    static CDF: OnceLock<Vec<f64>> = OnceLock::new();
    CDF.get_or_init(|| {
        let n = EN_VOCAB.len();
        let mut cum = Vec::with_capacity(n);
        let mut h = 0.0f64;
        for k in 1..=n {
            h += 1.0 / (k as f64).powf(1.07);
            cum.push(h);
        }
        let total = h;
        for c in cum.iter_mut() {
            *c /= total;
        }
        cum
    })
}

/// Zipf 采样词（离散精确逆 CDF；rank 1 = 最高频 "the"）。
pub fn zipf_word(rng: &mut Rng) -> &'static str {
    let cdf = zipf_cdf();
    let u = rng.unit();
    let idx = cdf.partition_point(|&c| c < u);
    EN_VOCAB[idx.min(cdf.len() - 1)]
}

/// EN 文档。
pub struct EnDoc {
    pub pk: String,
    pub title: String,
    pub body: String,
    pub num: i64,
    pub price: f64,
    pub flag: bool,
    pub cat: &'static str,
}

/// 生成 n 个 EN 文档（~80 词 body，Zipf 分布；title 6 词）。
pub fn gen_en_docs(n: usize, seed: u64) -> Vec<EnDoc> {
    let mut rng = Rng::new(seed);
    let cats = ["news", "blog", "wiki", "forum"];
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let words = |count: usize, rng: &mut Rng| -> String {
            (0..count)
                .map(|_| zipf_word(rng))
                .collect::<Vec<_>>()
                .join(" ")
        };
        out.push(EnDoc {
            pk: format!("k{i}"),
            title: words(6, &mut rng),
            body: words(80, &mut rng),
            num: rng.below(100_000) as i64,
            price: (rng.below(100_000) as f64) / 100.0,
            flag: rng.below(2) == 0,
            cat: cats[rng.below(4) as usize],
        });
    }
    out
}

/// ZH 句子池（jieba CutForSearch 可分词的真实组合语料）。
pub const ZH_SENTENCES: &[&str] = &[
    "人工智能正在改变世界的运作方式",
    "搜索引擎需要高效地处理海量文本数据",
    "全文索引的核心是倒排结构的设计与实现",
    "分布式系统的共识算法经过多年演进已经成熟",
    "数据库的查询优化器会重新排列连接顺序",
    "机器学习模型需要大量高质量的训练样本",
    "自然语言处理技术让计算机理解人类语言",
    "向量数据库为语义搜索提供了新的可能",
    "云计算平台按需分配计算存储与网络资源",
    "内存管理是高性能系统的关键挑战之一",
    "编译器优化技术显著提升程序运行速度",
    "网络协议栈的分层设计简化了复杂系统",
    "操作系统的调度器决定了任务的响应时间",
    "图形渲染管线把几何数据变成屏幕像素",
    "密码学算法保护数据传输的机密与完整",
    "区块链通过分布式账本实现可信记账",
    "物联网设备持续采集环境与状态数据",
    "自动驾驶系统融合多种传感器信息决策",
    "量化交易策略依赖低延迟的数据处理",
    "生物信息学用算法解读基因组序列",
    "天文学的数据处理揭示了宇宙的结构",
    "气象模型预测未来数天的天气变化",
    "城市规划需要考虑交通住房与环境",
    "教育技术的发展改变了课堂的形态",
    "医疗影像分析辅助医生诊断疾病",
    "金融风控模型评估贷款违约概率",
    "电商推荐系统根据行为预测兴趣",
    "物流网络优化降低运输与仓储成本",
    "智能制造推动工厂自动化升级",
    "能源管理平台监控电网的实时负载",
];

/// ZH 文档。
pub struct ZhDoc {
    pub pk: String,
    pub title: String,
    pub body: String,
    pub num: i64,
    pub cat: &'static str,
}

/// 生成 n 个 ZH 文档（body = 6 句组合）。
pub fn gen_zh_docs(n: usize, seed: u64) -> Vec<ZhDoc> {
    let mut rng = Rng::new(seed);
    let cats = ["科技", "生活", "财经", "体育"];
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let pick = |count: usize, rng: &mut Rng| -> String {
            (0..count)
                .map(|_| ZH_SENTENCES[rng.below(ZH_SENTENCES.len() as u64) as usize])
                .collect::<Vec<_>>()
                .join("，")
        };
        out.push(ZhDoc {
            pk: format!("k{i}"),
            title: pick(1, &mut rng),
            body: pick(6, &mut rng),
            num: rng.below(100_000) as i64,
            cat: cats[rng.below(4) as usize],
        });
    }
    out
}

/// numeric 混合文档。
pub struct NumDoc {
    pub pk: String,
    pub val_u32: u64,
    pub price: f64,
    pub flag: bool,
    pub cat: &'static str,
}

/// 生成 n 个数值文档（val_u32 长尾分布：多数小值少量大值）。
pub fn gen_num_docs(n: usize, seed: u64) -> Vec<NumDoc> {
    let mut rng = Rng::new(seed);
    let cats = ["a", "b", "c", "d", "e", "f", "g", "h"];
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        // 长尾：80% 在 [0, 1000)，20% 在 [1000, 1e6)
        let u = rng.unit();
        let v = if u < 0.8 {
            rng.below(1000)
        } else {
            1000 + rng.below(999_000)
        };
        out.push(NumDoc {
            pk: format!("k{i}"),
            val_u32: v,
            price: (rng.below(1_000_000) as f64) / 100.0,
            flag: rng.below(2) == 0,
            cat: cats[rng.below(8) as usize],
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_corpus_deterministic() {
        let a = gen_en_docs(10, 42);
        let b = gen_en_docs(10, 42);
        assert_eq!(
            a.iter().map(|d| d.body.len()).collect::<Vec<_>>(),
            b.iter().map(|d| d.body.len()).collect::<Vec<_>>()
        );
        assert_eq!(a[0].body, b[0].body);
        assert!(a[0].body.split(' ').count() >= 70, "body ~80 words");
        assert!(a.len() == 10);
    }

    #[test]
    fn test_zipf_common_word_hits() {
        let mut rng = Rng::new(7);
        let mut common = 0;
        for _ in 0..200 {
            let w = zipf_word(&mut rng);
            if EN_VOCAB[..10].contains(&w) {
                common += 1;
            }
        }
        assert!(common > 40, "Zipf 前排词应高频命中（got {common}/200）");
    }
}
