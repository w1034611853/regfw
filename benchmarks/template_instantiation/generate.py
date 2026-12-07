#!/usr/bin/env python3
"""Generate a BMU-shaped 527-register translation unit for compile/runtime studies."""
import argparse
from pathlib import Path

def entity(name: str, prefix: str, count: int, schema_mode: str) -> str:
    rows = [f"struct {name} : reg::RegEntityBundle {{", f"    REG_BUNDLE({name});"]
    for i in range(count):
        rows.append(f"    REG({prefix}{i:03d}, std::uint32_t, reg::at(0x{i * 4:x}));")
    if schema_mode == "explicit":
        members = ", ".join(f"&{name}::{prefix}{i:03d}" for i in range(count))
        rows.append(f"    REG_SCHEMA({members});")
    rows.append("};")
    return "\n".join(rows)

def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--pf", type=int, default=366)
    parser.add_argument("--vf", type=int, default=161)
    parser.add_argument("--vf-count", type=int, default=8)
    parser.add_argument("--schema-mode", choices=("auto", "explicit"), default="auto")
    args = parser.parse_args()
    if min(args.pf, args.vf, args.vf_count) < 1:
        parser.error("register and VF counts must be positive")

    source = [
        "#include <regfw/regfw.hpp>",
        "#include <chrono>",
        "#include <cstdint>",
        "#include <cstdlib>",
        "#include <iostream>",
        "#include <stdexcept>",
        "#include <string>",
        "",
        entity("BmuPfRegs", "PF", args.pf, args.schema_mode),
        "",
        entity("BmuVfRegs", "VF", args.vf, args.schema_mode),
        "",
        "struct BmuRoot : reg::Bundle {",
        "    REG_BUNDLE(BmuRoot);",
        "    REG_ENTITY(pf, BmuPfRegs, reg::entity().size_bytes(0x10000));",
        f"    REG_REPEAT_ENTITY(vf, BmuVfRegs, {args.vf_count},",
        "                      reg::entity().size_bytes(0x10000).stride(0x10000));",
        *(["    REG_SCHEMA(&BmuRoot::pf, &BmuRoot::vf);"] if args.schema_mode == "explicit" else []),
        "    REG_LAYOUT([](auto layout) {",
        "        namespace c = ::reg::compiled;",
        "        auto vf = [&](auto i) {",
        "            return c::view(\"VF_WINDOW\", 0x10000).map(layout.vf[i]);",
        "        };",
        "        return c::address_space(\"BMU\")",
        "            .map(c::view(\"PF_WINDOW\", 0x10000).map(layout.pf), 0)",
        f"            .map_repeat(\"VF\", 0x10000, ::reg::repeat({args.vf_count}).stride(0x10000), vf);",
        "    });",
        "};",
        "",
        "static std::uint64_t ns(std::chrono::steady_clock::time_point a,",
        "                       std::chrono::steady_clock::time_point b) {",
        "    return static_cast<std::uint64_t>(",
        "        std::chrono::duration_cast<std::chrono::nanoseconds>(b - a).count());",
        "}",
        "",
        "int main(int argc, char** argv) try {",
        "    const std::uint64_t iterations = argc > 1 ? std::stoull(argv[1]) : 1000000;",
        "    const auto t0 = std::chrono::steady_clock::now();",
        "    reg::RegisterBank<BmuRoot> bank(reg::space().name(\"BMU_TEMPLATE_BENCH\"));",
        "    const auto t1 = std::chrono::steady_clock::now();",
        "    bank.finish();",
        "    const auto t2 = std::chrono::steady_clock::now();",
        "    auto& map = bank.map();",
        "    constexpr std::uint64_t pf_addr = 0x190;",
        f"    constexpr std::uint64_t vf_addr = 0x10000 + ({args.vf_count - 1} * 0x10000) + 0x190;",
        "    std::uint64_t checksum = 0;",
        "    const auto t3 = std::chrono::steady_clock::now();",
        "    for (std::uint64_t i = 0; i < iterations; ++i) {",
        "        const auto address = (i & 1) ? pf_addr : vf_addr;",
        "        const auto value = static_cast<std::uint32_t>(i);",
        "        if (!map.mmio_write(address, value).success())",
        "            throw std::runtime_error(\"MMIO write failed\");",
        "        checksum += map.mmio_read(address);",
        "    }",
        "    const auto t4 = std::chrono::steady_clock::now();",
        "    std::cout << \"BENCH \" << ns(t0, t1) << ' ' << ns(t1, t2) << ' '",
        "              << ns(t3, t4) << ' ' << iterations << ' ' << checksum << '\\n';",
        "} catch (const std::exception& e) {",
        "    std::cerr << e.what() << '\\n';",
        "    return 1;",
        "}",
        "",
    ]
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text("\n".join(source), encoding="utf-8")

if __name__ == "__main__":
    main()
