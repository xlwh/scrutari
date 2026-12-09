//! Schema：字段类型声明（对齐 iresearch easy 的 text/keyword/number/double/
//! float/bool/stored-only），映射到核心引擎的 FieldFeatures 与编码约定。

/// 字段分析器（Text 字段用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnalyzerKind {
    /// standard：UAX#29 词元 + 小写 + NFC。
    Standard,
    /// keyword：整串单 token（raw，不分词）。
    Raw,
    /// ngram（min..=max，UTF-8 字符粒度）。
    Ngram { min: usize, max: usize },
    /// jieba CutForSearch（需 `chinese` feature）。
    Jieba,
}

/// 字段类型 → 核心特征与编码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldType {
    /// 全文（analyzer 分词 + norms + stored 可选）。
    Text {
        analyzer: AnalyzerKind,
        stored: bool,
    },
    /// 关键词（整串 raw term，可等值/前缀查询，stored）。
    Keyword,
    /// 64 位整数：zvlong 顺序保持 term（range）+ I64 fastfield。
    Number,
    /// 32 位浮点：zvfloat32 term + F64 fastfield（承载）。
    Float,
    /// 64 位浮点：zvfloat term + F64 fastfield。
    Double,
    /// 布尔："0"/"1" term + Bool fastfield。
    Boolean,
    /// 仅存储（不索引）。
    StoredOnly,
}

impl FieldType {
    /// 映射到核心 FieldFeatures。
    pub fn features(&self) -> scrutari::index::FieldFeatures {
        use scrutari::formats::fastfield::FFType;
        use scrutari::index::FieldFeatures;
        match self {
            FieldType::Text { .. } => FieldFeatures::text(),
            FieldType::Keyword => FieldFeatures {
                freq: true,
                pos: false,
                offsets: false,
                norms: false,
                values: None,
            },
            FieldType::Number => FieldFeatures::value(FFType::I64),
            FieldType::Float | FieldType::Double => FieldFeatures::value(FFType::F64),
            FieldType::Boolean => FieldFeatures::value(FFType::Bool),
            FieldType::StoredOnly => FieldFeatures::default(),
        }
    }
}

/// 单字段定义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDef {
    /// 字段名。
    pub name: String,
    /// 字段类型。
    pub kind: FieldType,
}

/// Schema：有序字段定义（声明顺序 = 字段 id 顺序，跨重启稳定）。
#[derive(Debug, Clone, Default)]
pub struct Schema {
    fields: Vec<FieldDef>,
    index: std::collections::HashMap<String, usize>,
}

impl Schema {
    /// 构建（builder 链式 `field()`）。
    pub fn builder() -> SchemaBuilder {
        SchemaBuilder { fields: Vec::new() }
    }

    /// 字段定义（按名）。
    pub fn field(&self, name: &str) -> Option<&FieldDef> {
        self.index.get(name).map(|&i| &self.fields[i])
    }

    /// 全部字段定义（声明顺序）。
    pub fn fields(&self) -> &[FieldDef] {
        &self.fields
    }
}

/// Schema 构建器。
#[derive(Debug, Default)]
pub struct SchemaBuilder {
    fields: Vec<FieldDef>,
}

impl SchemaBuilder {
    /// 新建空构建器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 声明一个字段（重名报错）。
    pub fn field(mut self, name: impl Into<String>, kind: FieldType) -> Result<Self, String> {
        let name = name.into();
        if name.is_empty() {
            return Err("field name must not be empty".into());
        }
        if self.fields.iter().any(|f| f.name == name) {
            return Err(format!("duplicate field '{name}'"));
        }
        self.fields.push(FieldDef { name, kind });
        Ok(self)
    }

    /// 便捷：标准全文（stored）。
    pub fn text(self, name: impl Into<String>) -> Result<Self, String> {
        self.field(
            name,
            FieldType::Text {
                analyzer: AnalyzerKind::Standard,
                stored: true,
            },
        )
    }

    /// 便捷：关键词（stored）。
    pub fn keyword(self, name: impl Into<String>) -> Result<Self, String> {
        self.field(name, FieldType::Keyword)
    }

    /// 构建 Schema。
    pub fn build(self) -> Schema {
        let mut index = std::collections::HashMap::with_capacity(self.fields.len());
        for (i, f) in self.fields.iter().enumerate() {
            index.insert(f.name.clone(), i);
        }
        Schema {
            fields: self.fields,
            index,
        }
    }
}
