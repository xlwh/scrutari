// M-compare：iresearch 端到端基准驱动（easy API，对齐 scrutari-bench 口径）。
//
// 用法：
//   ircompare index  --dataset en|zh|num --corpus <jsonl> --index <dir>
//                    [--commit-every 20000] [--jieba-dict <dir>]
//   ircompare search --dataset en|zh|num --index <dir>
//                    [--iters 100] [--warmup 10] [--topk 10]
//   ircompare count  --dataset en|zh|num --index <dir>   // 结果集对拍（无 Limit/TopN → total=全匹配）
//
// 输出 TSV（stderr 打印人工信息）：
//   WRITE\t<dataset>\t<docs>\t<secs>\t<docs_per_s>\t<bytes>\t<peak_rss_mb>
//   META\t<dataset>\tsegs=<n>\tdocs=<n>\tlive=<n>
//   Q\t<dataset>\t<case>\t<p50_us>\t<p99_us>\t<min_us>\t<mean_us>\t<iters>
//   T\t<dataset>\t<case>\t<total>
//
// 口径说明（与 scrutari-bench 对齐，详见 compare 报告）：
// - 时延口径 = measure_iters(warmup=10, iters=100)：排序后取
//   p50/p99/min/mean（线性索引 round(q*(n-1))），含查询构造+执行全程
//   （scrutari 侧 s.search 同含 prepare+execute）。
// - 分析器：EN=iresearch "text"（ICU，显式 stemming=false + stopwords=[]
//   对齐 scrutari standard 无词干/无停用词）；ZH=jieba（dict 目录传入）；
//   num=无文本字段（default_analyzer 仍需合法，给 text）。
// - norm=EasyFieldNorm::kNorm3（u8 SmallFloat，最接近 scrutari u8 norm）。
// - features=FREQ|POS（无 offsets，对齐 scrutari Text freq+pos）。

#include <algorithm>
#include <chrono>
#include <cinttypes>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <map>
#include <string>
#include <string_view>
#include <vector>

#include "analysis/analyzers.hpp"
#include "analysis/analyzer.hpp"
#include "analysis/jieba_token_stream.hpp"
#include "analysis/text_token_stream.hpp"
#include "easy/indexer.hpp"
#include "easy/options.hpp"
#include "easy/searcher.hpp"
#include "formats/formats.hpp"
#include "index/index_features.hpp"
#include "store/fs_directory.hpp"
#include "store/mmap_directory.hpp"

namespace easy = irs::easy;
namespace fs = std::filesystem;
using namespace std::chrono;

// ---------------------------------------------------------------- CLI ----

struct Args {
  std::string mode, dataset = "en", corpus, index, text;
  std::string jieba_dict = "/root/iresearch/third-party/install/share/cppjieba";
  int commit_every = 20000;
  int iters = 100;
  int warmup = 10;
  int topk = 10;
};

static Args ParseArgs(int argc, char** argv) {
  Args a;
  if (argc < 2) {
    std::cerr << "usage: ircompare <index|search|count> [key=value ...]\n";
    exit(1);
  }
  a.mode = argv[1];
  for (int i = 2; i < argc; ++i) {
    std::string s = argv[i];
    auto eq = s.find('=');
    if (eq == std::string::npos) continue;
    auto k = s.substr(0, eq), v = s.substr(eq + 1);
    if (k == "dataset") a.dataset = v;
    else if (k == "corpus") a.corpus = v;
    else if (k == "index") a.index = v;
    else if (k == "text") a.text = v;
    else if (k == "commit-every") a.commit_every = std::stoi(v);
    else if (k == "jieba-dict") a.jieba_dict = v;
    else if (k == "iters") a.iters = std::stoi(v);
    else if (k == "warmup") a.warmup = std::stoi(v);
    else if (k == "topk") a.topk = std::stoi(v);
  }
  if (a.mode != "index" && a.mode != "search" && a.mode != "count" &&
      a.mode != "tokens" && a.mode != "analyze") {
    std::cerr << "unknown mode: " << a.mode << "\n";
    exit(1);
  }
  return a;
}

// -------------------------------------------------------------- JSONL ----

struct EnDoc { std::string pk, title, body, cat; long long num; double price; bool flag; };
struct ZhDoc { std::string pk, title, body, cat; long long num; };
struct NumDoc { std::string pk, cat; long long val; double price; bool flag; };

// 定序 JSONL 的字段读取（语料字符串不含引号，见 corpus.rs dump）。
static std::string_view JField(std::string_view line, const char* key) {
  char pat[64];
  std::snprintf(pat, sizeof pat, "\"%s\":", key);
  const size_t i = line.find(pat);
  if (i == std::string_view::npos) {
    std::cerr << "jsonl 缺字段 " << key << ": " << line.substr(0, 60) << "\n";
    exit(2);
  }
  const size_t vs = i + std::strlen(pat);
  if (line[vs] == '"') {
    const size_t e = line.find('"', vs + 1);
    return line.substr(vs + 1, e - vs - 1);
  }
  const size_t e = line.find_first_of(",}", vs);
  return line.substr(vs, e - vs);
}

template <typename D, typename Parse>
static std::vector<D> LoadJsonl(std::string_view path, Parse parse) {
  std::ifstream f{std::string(path)};
  if (!f) {
    std::cerr << "cannot open corpus: " << path << "\n";
    exit(2);
  }
  std::vector<D> out;
  std::string line;
  while (std::getline(f, line)) {
    if (line.empty()) continue;
    out.push_back(parse(line));
  }
  return out;
}

static std::string Field(std::string_view line, const char* key) {
  return std::string(JField(line, key));
}

// ------------------------------------------------------------- timing ----

struct Lat { double p50, p99, mn, mean; size_t iters; };

// 镜像 scrutari-bench metrics.rs：warmup 后逐次计时，排序取
// p50/p99/min/mean（round(q*(n-1)) 线性索引），单位 ns。
template <typename F>
static Lat Measure(int warmup, int iters, F&& f) {
  for (int i = 0; i < warmup; ++i) f();
  std::vector<double> s;
  s.reserve(iters);
  for (int i = 0; i < iters; ++i) {
    const auto t = steady_clock::now();
    f();
    s.push_back(duration<double, std::nano>(steady_clock::now() - t).count());
  }
  std::sort(s.begin(), s.end());
  const auto p = [&](double q) { return s[static_cast<size_t>(std::llround(q * (s.size() - 1)))]; };
  double sum = 0;
  for (double v : s) sum += v;
  return Lat{p(0.50) / 1000.0, p(0.99) / 1000.0, s[0] / 1000.0, sum / s.size() / 1000.0, static_cast<size_t>(iters)};
}

static uint64_t DirBytes(const std::string& path) {
  uint64_t total = 0;
  std::error_code ec;
  for (auto it = fs::recursive_directory_iterator(path, ec);
       it != fs::recursive_directory_iterator(); it.increment(ec)) {
    if (it->is_regular_file()) total += it->file_size(ec);
  }
  return total;
}

static double VmHwmMb() {
  std::ifstream f("/proc/self/status");
  std::string line;
  while (std::getline(f, line)) {
    if (line.rfind("VmHWM:", 0) == 0) {
      long kb = 0;
      std::sscanf(line.c_str(), "VmHWM: %ld", &kb);
      return kb / 1024.0;
    }
  }
  return 0.0;
}

// ------------------------------------------------------------- options ----

// EN：text 分析器（ICU），显式关 stemming + 空 stopwords（对齐 scrutari
// standard：UAX#29+lowercase+NFC，无词干/无停用词）。
// 直接构造实例（绕过注册表：注册名走 type 系统推导，"text" 名查不到会
// 返回 nullptr 导致 segv——已踩坑）。
// 注意：text_token_stream::state_t 以 **引用** 持有 options/stopwords，
// 必须用静态生命周期对象承载（局部对象出函数即悬空 → segv，已踩坑）；
// jieba_token_stream 按值持有 options、词典走对象池，无此问题。
static irs::analysis::analyzer::ptr MakeTextAnalyzer() {
  static const irs::analysis::text_token_stream::options_t kOpts = [] {
    irs::analysis::text_token_stream::options_t o;
    o.locale = icu::Locale("en");
    o.stemming = false;
    o.explicit_stopwords_set = true;  // 空 stopwords 显式生效（防默认停用词表）
    return o;
  }();
  static const irs::analysis::text_token_stream::stopwords_t kNoStopwords;
  return std::make_unique<irs::analysis::text_token_stream>(kOpts, kNoStopwords);
}

static easy::Options MakeOptions(const Args& a) {
  easy::Options o;
  o.default_format = "1_5";
  o.default_scorer = "bm25";
  o.log_level = irs::log::Level::kError;
  // 对齐 scrutari Text 字段：freq+pos（norms 由 IndexerOptions.field_norm 承载）
  o.default_scorer_features = irs::IndexFeatures::FREQ | irs::IndexFeatures::POS;
  if (a.dataset == "zh") {
    o.default_analyzer = "jieba";
    o.extra_analyzer_provider = [dict = a.jieba_dict](std::string_view name)
      -> irs::analysis::analyzer::ptr {
      if (name == "jieba") {
        irs::analysis::jieba_token_stream::options_t ao;
        ao.dict_dir = dict;
        return std::make_unique<irs::analysis::jieba_token_stream>(std::move(ao));
      }
      return nullptr;
    };
  } else {
    o.default_analyzer = "text";
    o.extra_analyzer_provider =
      [](std::string_view name) -> irs::analysis::analyzer::ptr {
      if (name == "text") return MakeTextAnalyzer();
      return nullptr;
    };
  }
  return o;
}

// ------------------------------------------------------------ index 模式 ----

static int ModeIndex(const Args& a) {
  easy::SetOptions(MakeOptions(a));

  fs::remove_all(a.index);
  fs::create_directories(a.index);

  // 语料预载（不计时，与 scrutari build_index 一致：计时只含写索引）
  std::vector<EnDoc> en;
  std::vector<ZhDoc> zh;
  std::vector<NumDoc> num;
  size_t n = 0;
  if (a.dataset == "en") {
    en = LoadJsonl<EnDoc>(a.corpus, [](std::string_view l) {
      return EnDoc{Field(l, "pk"), Field(l, "title"), Field(l, "body"),
                   Field(l, "cat"), std::stoll(std::string(JField(l, "num"))),
                   std::stod(std::string(JField(l, "price"))),
                   JField(l, "flag") == "true"};
    });
    n = en.size();
  } else if (a.dataset == "zh") {
    zh = LoadJsonl<ZhDoc>(a.corpus, [](std::string_view l) {
      return ZhDoc{Field(l, "pk"), Field(l, "title"), Field(l, "body"),
                   Field(l, "cat"), std::stoll(std::string(JField(l, "num")))};
    });
    n = zh.size();
  } else {
    num = LoadJsonl<NumDoc>(a.corpus, [](std::string_view l) {
      return NumDoc{Field(l, "pk"), Field(l, "cat"),
                    std::stoll(std::string(JField(l, "val"))),
                    std::stod(std::string(JField(l, "price"))),
                    JField(l, "flag") == "true"};
    });
    n = num.size();
  }
  std::cerr << "[ircompare] corpus loaded: " << n << " docs\n";

  irs::FSDirectory dir(std::string(a.index));
  easy::IndexerOptions iopts;
  iopts.field_norm = easy::EasyFieldNorm::kNorm3;
  iopts.store_indexed_fields = false;
  easy::Indexer idx(dir, iopts);

  const auto t0 = steady_clock::now();
  easy::DocId id = 0;
  size_t since_commit = 0;
  for (size_t i = 0; i < n; ++i) {
    // Document 必须在 Indexer::Commit() 之前析构：Document 析构才真正把
    // doc 落入 segment_writer（IndexWriter::Document::~Document →
    // segment commit）；writer Commit 会重置段状态，此后析构悬挂引用
    // → segv（M-compare 多 commit 路径首次暴露，demo 单 commit 不触发）。
    {
      auto doc = idx.NewDocument(id++);
      if (a.dataset == "en") {
        const auto& d = en[i];
        (*doc)
          .Keyword("pk", d.pk)
          .Text("title", d.title)
          .Text("body", d.body)
          .Number("num", d.num)
          .Double("price", d.price)
          .Boolean("flag", d.flag)
          .Keyword("cat", d.cat)
          .Commit();
      } else if (a.dataset == "zh") {
        const auto& d = zh[i];
        (*doc)
          .Keyword("pk", d.pk)
          .Text("title", d.title)
          .Text("body", d.body)
          .Number("num", d.num)
          .Keyword("cat", d.cat)
          .Commit();
      } else {
        const auto& d = num[i];
        (*doc)
          .Keyword("pk", d.pk)
          .Number("val", d.val)
          .Double("price", d.price)
          .Boolean("flag", d.flag)
          .Keyword("cat", d.cat)
          .Commit();
      }
    }
    if (++since_commit == static_cast<size_t>(a.commit_every)) {
      idx.Commit();  // writer flush（对齐 scrutari 20k-doc commit 段）
      since_commit = 0;
    }
  }
  idx.Commit();
  const double secs = duration<double>(steady_clock::now() - t0).count();
  const uint64_t bytes = DirBytes(a.index);

  std::printf("WRITE\t%s\t%zu\t%.3f\t%.0f\t%" PRIu64 "\t%.1f\n", a.dataset.c_str(),
              n, secs, n / secs, bytes, VmHwmMb());
  std::fflush(stdout);
  return 0;
}

// ------------------------------------------------------------- cases ----

struct Case {
  const char* name;
  void (*build)(easy::Query&);
};

static const std::vector<Case>& Cases(const std::string& ds) {
  static const std::vector<Case> kEn = {
    {"term_common(body:the)",
     [](easy::Query& q) { q.Must().Term("body", std::string_view("the")); }},
    {"term_medium(body:people)",
     [](easy::Query& q) { q.Must().Term("body", std::string_view("people")); }},
    {"term_rare(body:tundra)",
     [](easy::Query& q) { q.Must().Term("body", std::string_view("tundra")); }},
    {"and(people,world)",
     [](easy::Query& q) {
       q.Must().Term("body", std::string_view("people"))
         .Term("body", std::string_view("world"));
     }},
    {"or4(fox,dog,river,night)",
     [](easy::Query& q) {
       q.Should(1)
         .Term("body", std::string_view("fox"))
         .Term("body", std::string_view("dog"))
         .Term("body", std::string_view("river"))
         .Term("body", std::string_view("night"));
     }},
    {"phrase(quick brown)",
     [](easy::Query& q) { q.Must().Phrase("body", std::string_view("quick brown")); }},
    {"prefix(go*)",
     [](easy::Query& q) { q.Must().Prefix("body", std::string_view("go")); }},
    {"wildcard(qu_ck)",
     // iresearch 通配符为 SQL 风格：%/_/\；scrutari 为 * / ?。
     // 等价 pattern：iresearch "qu_ck" ≡ scrutari "qu?ck"（均匹配 quick）
     [](easy::Query& q) { q.Must().Wildcard("body", std::string_view("qu_ck")); }},
    {"range(num 10k..20k)",
     [](easy::Query& q) { q.Must().Range("num", static_cast<int64_t>(10000), static_cast<int64_t>(20000), true, false); }},
    {"field_exists(num)",
     [](easy::Query& q) { q.Must().Exists("num"); }},
    {"term(cat:news)",
     [](easy::Query& q) { q.Must().Term("cat", std::string_view("news")); }},
  };
  static const std::vector<Case> kZh = {
    {"term_common(body:数据)",
     [](easy::Query& q) { q.Must().Term("body", std::string_view("数据")); }},
    {"term_rare(body:基因组)",
     [](easy::Query& q) { q.Must().Term("body", std::string_view("基因组")); }},
    {"probe_term(全文)",
     [](easy::Query& q) { q.Must().Term("body", std::string_view("全文")); }},
    {"probe_term(索引)",
     [](easy::Query& q) { q.Must().Term("body", std::string_view("索引")); }},
    {"probe_phrase_t(全文索引全文索引)",
     [](easy::Query& q) { q.Must().Phrase("body", std::string_view("全文索引全文索引")); }},
    {"or2(数据,系统)",
     [](easy::Query& q) {
       q.Should(1)
         .Term("body", std::string_view("数据"))
         .Term("body", std::string_view("系统"));
     }},
    {"phrase(倒排结构)",
     // 选词标准：倒排+结构均为词典词且无全词重叠发射（两引擎 token 序列
     // 均为 [倒排,结构]，经 tokens dump 验证）；"全文索引" 类全词+子词
     // 重叠场景受 cppjieba/jieba-rs 发射序与 iresearch std::sort 不稳定
     // 排序影响，不作性能集 case（差异作为分析器发现写入报告）。
     [](easy::Query& q) { q.Must().Phrase("body", std::string_view("倒排结构")); }},
  };
  static const std::vector<Case> kNum = {
    {"range_narrow(val 100..200)",
     [](easy::Query& q) { q.Must().Range("val", static_cast<int64_t>(100), static_cast<int64_t>(200), true, false); }},
    {"range_medium(val 0..10000)",
     [](easy::Query& q) { q.Must().Range("val", static_cast<int64_t>(0), static_cast<int64_t>(10000), true, false); }},
    {"range_wide(val 1000..1e6)",
     [](easy::Query& q) { q.Must().Range("val", static_cast<int64_t>(1000), static_cast<int64_t>(1000000), true, false); }},
    {"field_exists(val)",
     [](easy::Query& q) { q.Must().Exists("val"); }},
    {"term(flag:1)",
     [](easy::Query& q) { q.Must().Term("flag", true); }},
    {"and(range,cat=a)",
     [](easy::Query& q) {
       q.Must()
         .Range("val", static_cast<int64_t>(0), static_cast<int64_t>(10000), true, false)
         .Term("cat", std::string_view("a"));
     }},
  };
  if (ds == "en") return kEn;
  if (ds == "zh") return kZh;
  return kNum;
}

// ------------------------------------------------------- search/count ----

static int ModeSearchOrCount(const Args& a, bool count_mode) {
  easy::SetOptions(MakeOptions(a));

  // 读路径口径：两侧均 mmap（M10a 发现 scrutari File 逐块 pread 有系统调用
  // 开销；iresearch FSDirectory 为 buffered input、其 bench 工具原生支持
  // mmap——最终测量统一 mmap，报告注明）。index 写入保持 FSDirectory。
  irs::MMapDirectory dir(std::filesystem::path(a.index));
  easy::Searcher searcher(dir);
  std::printf("META\t%s\tsegs=%llu\tdocs=%llu\tlive=%llu\n", a.dataset.c_str(),
              static_cast<unsigned long long>(searcher.SegmentsCount()),
              static_cast<unsigned long long>(searcher.DocumentsCount()),
              static_cast<unsigned long long>(searcher.LiveDocumentsCount()));
  std::fflush(stdout);

  const auto& cases = Cases(a.dataset);

  for (const auto& c : cases) {
    if (count_mode) {
      // 结果集对拍：不设 LimitN/TopN（NEED_LIMIT=limit>0）→ total=全匹配
      auto q = searcher.NewQuery();
      c.build(*q);
      easy::QueryResult res;
      searcher.Execute(*q, res);
      std::printf("T\t%s\t%s\t%zu\n", a.dataset.c_str(), c.name, res.total);
      std::fflush(stdout);
      continue;
    }
    const Lat lat = Measure(a.warmup, a.iters, [&] {
      auto q = searcher.NewQuery();
      c.build(*q);
      q->TopN(a.topk);
      easy::QueryResult res;
      searcher.Execute(*q, res);
      (void)res.docs.size();
    });
    std::printf("Q\t%s\t%s\t%.1f\t%.1f\t%.1f\t%.1f\t%zu\n", a.dataset.c_str(),
                c.name, lat.p50, lat.p99, lat.mn, lat.mean, lat.iters);
    std::fflush(stdout);
  }
  return 0;
}

// analyze 微基准：量化分析器"构造+reset+整文分词"单次成本（写路径分解用
// ——easy 每次 Text()/Term() 字段均新建分析器实例，EN=ICU 构造重）。
static int ModeAnalyze(const Args& a) {
  easy::SetOptions(MakeOptions(a));
  const int iters = a.iters;
  // 单独量化"仅构造"与"构造+分词"两档
  double t_ctor = 0, t_full = 0;
  {
    const auto t0 = steady_clock::now();
    for (int i = 0; i < iters; ++i) {
      auto s = easy::GetAnalyzer("");
      (void)s;
    }
    t_ctor = duration<double>(steady_clock::now() - t0).count() / iters;
  }
  {
    const auto t0 = steady_clock::now();
    for (int i = 0; i < iters; ++i) {
      auto s = easy::GetAnalyzer("");
      s->reset("the quick brown fox jumps over the lazy dog again and again");
      while (s->next()) {
      }
    }
    t_full = duration<double>(steady_clock::now() - t0).count() / iters;
  }
  std::printf("ANALYZE\t%s\tctor_us=%.1f\tfull_us=%.1f\titers=%d\n",
              a.dataset.c_str(), t_ctor * 1e6, t_full * 1e6, iters);
  std::fflush(stdout);
  return 0;
}

// tokens 模式：dump 默认分析器（dataset 侧）对 text 的 token 序列
// （term + offset.start）——ZH phrase 差异诊断用（同起点子词排序实证）。
static int ModeTokens(const Args& a) {
  easy::SetOptions(MakeOptions(a));
  auto stream = easy::GetAnalyzer("");
  if (!stream) {
    std::cerr << "analyzer not available\n";
    return 1;
  }
  stream->reset(std::string_view(a.text));
  std::printf("TOKENS\t%s\n", a.text.c_str());
  const auto* term = irs::get<irs::term_attribute>(*stream);
  const auto* off = irs::get<irs::offset>(*stream);
  size_t seq = 0;
  while (stream->next()) {
    std::printf("  [%zu] %.*s  start=%u end=%u\n", seq++,
                static_cast<int>(term->value.size()),
                reinterpret_cast<const char*>(term->value.data()),
                off ? off->start : 0, off ? off->end : 0);
  }
  return 0;
}

int main(int argc, char** argv) {
  const Args a = ParseArgs(argc, argv);
  if (a.mode == "index") return ModeIndex(a);
  if (a.mode == "tokens") return ModeTokens(a);
  if (a.mode == "analyze") return ModeAnalyze(a);
  return ModeSearchOrCount(a, a.mode == "count");
}
