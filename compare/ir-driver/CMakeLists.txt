# M-compare：iresearch 端到端基准驱动构建（镜像 demo/CMakeLists.txt 链接配方，
# 指向 /root/iresearch 构建树而非安装包）。
PROJECT(comdriver)
CMAKE_MINIMUM_REQUIRED(VERSION 3.10 FATAL_ERROR)

SET(CMAKE_CXX_STANDARD 20)
# 与 iresearch 主构建 ABI/宏完全一致（摘自 build/compile_commands.json
# 中 extension/easy/indexer.cpp 的编译参数，2026-12-10）
ADD_DEFINITIONS(-D_GLIBCXX_USE_CXX11_ABI=0 -DBOOST_TEXT_DISABLE_CONCEPTS
  -DEASY_EXTENSION -DUNICODE -D_UNICODE)
ADD_COMPILE_OPTIONS(-fsized-deallocation)

SET(IRESEARCH_ROOT /root/iresearch CACHE PATH "iresearch 构建树根")

SET(ABSL_LIBS
  absl_city
  absl_crc_cpu_detect
  absl_crc_internal
  absl_crc32c
  absl_hash
  absl_low_level_hash
  absl_raw_hash_set
  absl_raw_logging_internal
  absl_strings
)
SET(DEP_LIBS
  atomic
  dl
  lz4
  simdcomp-static
  text
  velocypack
  icuuc
  icui18n
  icudata
  stemmer-static
  ${ABSL_LIBS}
)
SET(IRESEARCH_LIBS
  iresearch-easy-s
  iresearch-s
  analyzer-text-s
  analyzer-jieba-s
  analyzer-segmentation-s
  directory-ucs-s
  format-1_0-s
  scorer-bm25-s
  scorer-tfidf-s
  iresearch-s
)

INCLUDE_DIRECTORIES(
  ${IRESEARCH_ROOT}/core
  ${IRESEARCH_ROOT}/extension
  ${IRESEARCH_ROOT}/external
  ${IRESEARCH_ROOT}/external/frozen/include
  ${IRESEARCH_ROOT}/third-party/build/abseil-cpp/source
  ${IRESEARCH_ROOT}/third-party/build/velocypack/source/include
  ${IRESEARCH_ROOT}/third-party/install/include
)

LINK_DIRECTORIES(
  ${IRESEARCH_ROOT}/build/bin
  ${IRESEARCH_ROOT}/third-party/install/lib
  ${IRESEARCH_ROOT}/third-party/build/icu/source/icu4c/source/lib
  ${IRESEARCH_ROOT}/third-party/build/snowball/source
)

ADD_EXECUTABLE(ircompare src/comdriver.cpp)
TARGET_LINK_LIBRARIES(ircompare ${IRESEARCH_LIBS} ${DEP_LIBS})
