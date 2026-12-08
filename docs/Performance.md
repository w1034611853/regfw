# 同步版性能与复测

[返回 README](../README.md) · [基准构建与运行](../benchmarks/README.md)

复测从相同优化等级的配套头文件和库构建消费者，记录请求分布、日志与回调配置，单核交替测量并比对读回、存储与回调效果。库内微基准入口见 `benchmarks/init.cpp`、`benchmarks/mmio.cpp` 和 `benchmarks/formula_scale.cpp`。

`v0.38.0-sync` 之前的历史交付报告与实验数据归档在 [v0.38.0-sync 标签](https://github.com/w1034611853/regfw/tree/v0.38.0-sync/docs)。
