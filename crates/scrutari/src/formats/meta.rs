//! 段元数据（JSON + 文件清单，两阶段提交语义在 M3 IndexWriter 层完成）。

use serde::{Deserialize, Serialize};

/// 单字段元信息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FieldMeta {
    /// 字段 id（段内唯一，按首次出现顺序分配）。
    pub id: u32,
    /// 字段名。
    pub name: String,
    /// 是否写入 positions。
    pub pos: bool,
    /// 是否写入 offsets（蕴含 pos）。
    pub offsets: bool,
    /// 是否有 norms 列。
    pub norms: bool,
    /// fastfield 数值列类型判别值（None = 无；Some = crate::formats::fastfield::FFType::as_u8）。
    #[serde(default)]
    pub ff_type: Option<u8>,
    /// 该字段有 token 的文档数（BM25 idf 用）。
    #[serde(default)]
    pub docs_with_field: u32,
    /// 该字段总 token 出现次数（BM25 avg_len 用）。
    #[serde(default)]
    pub total_term_freq: u64,
}

impl FieldMeta {
    /// 构造字段元信息（无 fastfield）。
    pub fn new(id: u32, name: impl Into<String>, pos: bool, offsets: bool, norms: bool) -> Self {
        FieldMeta {
            id,
            name: name.into(),
            pos,
            offsets,
            norms,
            ff_type: None,
            docs_with_field: 0,
            total_term_freq: 0,
        }
    }
}

/// 段元数据。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentMeta {
    /// 段名（文件名前缀）。
    pub name: String,
    /// 文档数（含已删除）。
    pub doc_count: u32,
    /// 存活文档数（docs_mask 过滤后）。
    pub live_doc_count: u32,
    /// 版本号（docs_mask 每次变更 +2，对齐 iresearch 语义）。
    pub version: u32,
    /// 段文件清单（供 directory_cleaner 与恢复校验）。
    pub files: Vec<String>,
    /// 字段元信息（按 id 升序）。
    pub fields: Vec<FieldMeta>,
}

impl SegmentMeta {
    /// 依据 docs_mask 大小推导 live 数并校正。
    pub fn with_live(mut self, live: u32) -> Self {
        self.live_doc_count = live;
        self
    }

    /// 按 id 取字段元信息。
    pub fn field(&self, id: u32) -> Option<&FieldMeta> {
        self.fields.iter().find(|f| f.id == id)
    }

    /// 按名称取字段元信息。
    pub fn field_by_name(&self, name: &str) -> Option<&FieldMeta> {
        self.fields.iter().find(|f| f.name == name)
    }

    /// 序列化为 JSON 字节。
    pub fn to_json(&self) -> crate::error::Result<Vec<u8>> {
        serde_json::to_vec(self).map_err(|e| {
            crate::error::ScrutariError::Unsupported(format!("segment meta serialize: {e}"))
        })
    }

    /// 从 JSON 字节反序列化。
    pub fn from_json(bytes: &[u8]) -> crate::error::Result<Self> {
        serde_json::from_slice(bytes)
            .map_err(|e| crate::error::ScrutariError::CorruptedMsg(format!("segment meta: {e}")))
    }
}
