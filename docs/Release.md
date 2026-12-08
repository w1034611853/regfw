# 构建与文档维护

[返回 README](../README.md) · [版本变化](../CHANGELOG.md)

## 更新示例后同步文档

在 SDK 根目录执行（源码树缺少 bundled hlog 时，configure 另传 `HLog_ROOT`）：

```sh
cmake -S . -B build -DREGFW_BUILD_EXAMPLES=ON -DCMAKE_BUILD_TYPE=Release
cmake --build build --parallel 2
python3 scripts/update_docs.py --build-dir build
ctest --test-dir build --output-on-failure
python3 scripts/update_docs.py --check --build-dir build
```

文档代码块从 `examples/quickstart.cpp`、`examples/pf_vf_layout.hpp`、`examples/pf_vf.cpp` 的 DOC 标记提取；报告标题来自 `include/regfw/layout_titles.hpp`。`docs/output/` 保存当前 PF/VF 示例生成的输出。不要手工编辑 GENERATED 区域或输出快照。

检查模式只读，任何不同即失败；不带 `--build-dir` 时检查代码片段、标题、版本、公开示例清单和相对 Markdown 文件链接，带该参数还运行示例并逐字比对输出。检查不会用新输出悄悄覆盖旧文档。
