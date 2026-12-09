# 分析器与 iresearch 语义对拍差异记录（M1）

事实源：本文件记录 Scrutari 分析器与 iresearch `core/analysis` + `extension/analysis` 的
语义对齐情况与已知差异。新增差异必须回写本文件。

## 对齐方式

- 金样测试：优先移植 iresearch 测试文件中的期望值
  （`tests/analysis/ngram_token_stream_test.cpp` 的 1-gram/2-gram 多字节金样、
  截断 UTF-8 金样等已移植到 `analysis::ngram` 单测）。
- 源码核对：text/ngram/delimiter 的语义均逐行核对过 iresearch 源码后实现
  （见下表"核对文件"列）。

## 各分析器对齐状态

| 分析器 | iresearch 对应 | 核对文件 | 对齐状态 |
|---|---|---|---|
| raw | easy Keyword 语义 | - | 单 token 全文 |
| text/standard | text_token_stream | text_token_stream.cpp:process_term/next_word | 分词→NFC→case→accent→stopword→stem 顺序一致；offsets=原 UTF-8 字节偏移；word position +1 |
| ngram | ngram_token_stream（独立） | ngram_token_stream.cpp:next/emit_original/reset | 滑窗/emit_original/marker/position 语义一致（金样移植） |
| delimiter | delimited_token_stream | delimited_token_stream.cpp:next/reset | 空段发射、start=prev_end+delim_len、首 token start=0 一致 |
| stopwords | token_stopwords_stream | - | 直通过滤、position 压缩 |
| stemmer | text_token_stemming_stream + snowball | - | rust-stemmers 与 libstemmer 同源（snowball） |
| pipeline | pipeline_token_stream | pipeline_token_stream.cpp | term 取末级 + offset 重锚定一致；increment 语义近似（见差异 #3） |
| jieba | extension/analysis jieba_token_stream | jieba-rs 0.7.4 cut_for_search | CutForSearch 子词发射顺序与 cppjieba 一致（2-gram→3-gram→全词，词典命中过滤）；offsets=原文偏移 |

## 已知差异（有意/限制）

1. **word 边界：UAX#29 vs ICU BreakIterator**
   - 英文/数字场景两者一致（含 "12.34"、"example.com" 类连写）。
   - ICU 可用 locale 词典对 zh/ja/th 做词典分词；UAX#29 对 Han 字符逐字成词。
     缓解：中文走 jieba 分析器（语义对齐 extension/analysis）；ja/th 词典分词为
     P2 限制（当前依赖用户为中文场景选择 jieba）。
   - Katakana 连续段两者均成词（UAX#29 WB13c ≈ ICU）。

2. **case 转换：Unicode default vs ICU locale**
   - `to_lowercase/to_uppercase` 为 Unicode 默认映射，不感知 locale；
     ICU `toLower(locale)` 在 Turkish（i/İ）等 locale 有特例。
     影响面：Turkish 文本召回差异；已在差异清单中显式接受。

3. **pipeline increment 语义（近似实现）**
   - iresearch：逐级 increment 累加 + 子级 reset 抵消（max→0 -1 / rollback +1）。
   - Scrutari：token 携带绝对 position，pipeline 输出 position =
     上级 token 绝对 position + 末级相对 position。
   - 常见组合（text→stemmer、delimiter→text、delimiter→stemmer、
     text→stopwords→stemmer）结果与 iresearch 一致；
     非线性组合（中间级发射多 token 且 position 交叉）存在理论差异。
   - 对本引擎无召回影响：建索引与查询使用同一实现，position 体系自洽。

4. **jieba 词典版本**
   - jieba-rs 内置词典版本与 cppjieba（iresearch 绑定）版本可能不完全一致，
     切分歧义句（如"小明硕士毕业于中国科学院计算所"）结果可能有差异；
     差异通过 golden 测试冻结（以 jieba-rs 当前词典为准）。

5. **stopword 比较基准**
   - iresearch 与 Scrutari 均为"处理后 term 与停用词表逐字节比较"（一致）。

6. **pipeline reset 失败容忍**
   - iresearch：某级 reset 失败 → 整个文档处理失败。
   - Scrutari：跳过该上级 token，继续处理（宽容版，避免单条脏数据中断建索引）。

## 移植的金样测试索引

- `analysis::ngram::tests::test_1gram_utf8_golden` ← ngram_token_stream_test.cpp "1-gram"
- `analysis::ngram::tests::test_1gram_truncated_utf8` ← 同上（截断 UTF-8 尾字节）
- `analysis::ngram::tests::test_2gram_utf8_golden` ← ngram_token_stream_test.cpp "2-gram"
- delimiter / text / pipeline 金样：按源码语义推演 + 自建（见各模块 tests）。
