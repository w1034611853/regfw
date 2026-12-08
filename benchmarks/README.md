# regfw 性能基准入口

启用 `-DREGFW_BUILD_BENCHMARKS=ON` 构建微基准可执行文件：

```sh
cmake -S . -B build -G Ninja -DCMAKE_BUILD_TYPE=Release -DREGFW_BUILD_BENCHMARKS=ON
cmake --build build --target bench_init_formula bench_mmio_dynamic bench_mmio_formula bench_scale_formula --parallel 2
REGFW_BENCH_BUILD=build python3 benchmarks/measure_formula.py
```

- `init.cpp`（`bench_init_formula`）：初始化耗时与内存。
- `mmio.cpp`（`bench_mmio_dynamic` / `bench_mmio_formula`）：MMIO 解码与分发吞吐，支持 `REGFW_BENCH_PRE_ACCESS=none|global|view|both`。
- `formula_scale.cpp`（`bench_scale_formula`）：大规模布局安装与解码。
