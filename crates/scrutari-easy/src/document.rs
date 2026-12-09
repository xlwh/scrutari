//! Document builder：类型化字段值集合（插入时按 Schema 分派编码）。

/// 文档字段值。
#[derive(Debug, Clone, PartialEq)]
pub enum DocValue {
    /// 文本（Text/Keyword 字段）。
    Text(String),
    /// 字节（StoredOnly 字段）。
    Bytes(Vec<u8>),
    /// 64 位整数（Number 字段）。
    Int(i64),
    /// 32 位浮点（Float 字段）。
    Float(f32),
    /// 64 位浮点（Double 字段）。
    Double(f64),
    /// 布尔（Boolean 字段）。
    Bool(bool),
}

/// 文档（字段名 → 值的有序集合；重复字段名 = 重复插入，按 Schema 允许
/// Text 多值）。
#[derive(Debug, Clone, Default)]
pub struct Document {
    values: Vec<(String, DocValue)>,
}

impl Document {
    /// 新建空文档。
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加 Text 值（Text/Keyword 字段）。
    pub fn text(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.values
            .push((name.into(), DocValue::Text(value.into())));
        self
    }

    /// 追加 Bytes 值（StoredOnly 字段）。
    pub fn stored(mut self, name: impl Into<String>, value: impl Into<Vec<u8>>) -> Self {
        self.values
            .push((name.into(), DocValue::Bytes(value.into())));
        self
    }

    /// 追加整数（Number 字段）。
    pub fn number(mut self, name: impl Into<String>, value: i64) -> Self {
        self.values.push((name.into(), DocValue::Int(value)));
        self
    }

    /// 追加 32 位浮点（Float 字段）。
    pub fn float(mut self, name: impl Into<String>, value: f32) -> Self {
        self.values.push((name.into(), DocValue::Float(value)));
        self
    }

    /// 追加 64 位浮点（Double 字段）。
    pub fn double(mut self, name: impl Into<String>, value: f64) -> Self {
        self.values.push((name.into(), DocValue::Double(value)));
        self
    }

    /// 追加布尔（Boolean 字段）。
    pub fn boolean(mut self, name: impl Into<String>, value: bool) -> Self {
        self.values.push((name.into(), DocValue::Bool(value)));
        self
    }

    /// 全部字段值（声明顺序无关，插入时按 Schema 分派）。
    pub fn values(&self) -> &[(String, DocValue)] {
        &self.values
    }
}
