#include <regfw/regfw.hpp>
#include <array>
#include <cstdint>
#include <iostream>
#include <stdexcept>
#include <string_view>
#include <time.h>
#include <vector>

namespace {
constexpr unsigned trace_len = 65536, operations = trace_len * 32;
constexpr std::uint32_t callback_xor = 0x5a5a0000;
constexpr unsigned vf_words = 128;
constexpr std::array<std::uint32_t, 8> vf_routes{3, 7, 0, 6, 1, 5, 2, 4};
bool view_alias = false;

void set_info_logger(reg::RegisterMap& map, std::string_view mode) {
    if (mode == "info-logger-read") {
        auto* logger = hlog_register_logger("bench", "benchmark", HLOG_LEVEL_INFO);
        if (!logger)
            throw std::runtime_error("could not create the HLog INFO logger");
        map.set_logger(logger);
    }
}

std::uint64_t thread_ns() {
    timespec time{};
    if (clock_gettime(CLOCK_THREAD_CPUTIME_ID, &time) != 0)
        throw std::runtime_error("clock_gettime");
    return std::uint64_t(time.tv_sec) * 1'000'000'000 + time.tv_nsec;
}

std::uint32_t initial(std::uint32_t index) {
    return 0x12340000 + index * 37;
}

std::vector<std::uint32_t> trace(unsigned words, bool hot, unsigned base, unsigned access_size) {
    std::uint32_t state = 0x12345678;
    std::vector<std::uint32_t> addresses(trace_len);
    for (auto& address : addresses) {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        unsigned slot = hot ? 3 : state & (words - 1);
        unsigned lane = access_size == 1 ? (state >> 16) & 3 : 0;
        address = base + slot * 4 + lane;
    }
    return addresses;
}

template <class F>
std::uint64_t run(F& operation, const std::vector<std::uint32_t>& addresses, unsigned count) {
    std::uint64_t result = 0;
    for (unsigned i = 0; i < count; ++i)
        result += operation(addresses[i & (trace_len - 1)], i);
    asm volatile("" : "+r"(result) : : "memory");
    return result;
}

template <class Registers>
void measure(std::string_view mode, reg::RegisterMap& map, Registers& registers,
             unsigned words, unsigned base, std::uint64_t setup_ns, const std::uint64_t& callbacks) {
    unsigned access_size = mode == "byte-read" ? 1 : 4;
    auto addresses = trace(words, mode == "hot-read", base, access_size);
    for (unsigned i = 0; i < words; ++i)
        registers.at(i).ref() = initial(i);
    std::uint64_t errors = 0;
    bool write = mode == "random-write";
    const auto start = [&] {
        auto operation = [&](std::uint32_t address, std::uint32_t value) -> std::uint64_t {
            if (write) {
                auto result = map.try_mmio_write_sized(address, value, 4);
                errors += result.result != reg::RegMemTxResult::Ok;
                return 0;
            }
            auto result = map.try_mmio_read_sized(address, access_size);
            errors += result.result != reg::RegMemTxResult::Ok;
            return result.value;
        };
        run(operation, addresses, trace_len);
        const auto start_ns = thread_ns();
        const auto checksum = run(operation, addresses, operations);
        return std::pair{thread_ns() - start_ns, checksum};
    }();
    bool inspect_info = mode == "callback-info-read";
    bool callback = mode == "callback-read" || inspect_info;
    if (errors || callbacks != (callback ? operations + trace_len : 0))
        throw std::runtime_error("MMIO or callback check failed");
    if (write) {
        std::vector<std::uint32_t> expected(words);
        for (unsigned i = 0; i < words; ++i)
            expected[i] = initial(i);
        for (unsigned i = 0; i < trace_len; ++i)
            expected[(addresses[i] - base) / 4] = operations - trace_len + i;
        for (unsigned i = 0; i < words; ++i)
            if (registers.at(i).ref() != expected[i])
                throw std::runtime_error("final stored value mismatch");
    } else {
        std::uint64_t expected = 0;
        for (const auto address : addresses) {
            auto slot = (address - base) / 4;
            if (mode == "vf-remap-read")
                slot = vf_routes[slot / vf_words] * vf_words + slot % vf_words;
            auto value = initial(slot);
            if (access_size == 1)
                expected += (value >> ((address & 3) * 8)) & 0xff;
            else if (inspect_info)
                expected += value ^ callback_xor ^ (address >> 2) ^ (value >> 16);
            else
                expected += value ^ (callback ? callback_xor : 0);
        }
        if (start.second != expected * (operations / trace_len))
            throw std::runtime_error("read checksum mismatch");
    }
    std::cout << mode << ' ' << double(start.first) / operations << ' ' << setup_ns
              << ' ' << start.second << '\n';
}

template <unsigned Words>
struct ViewRegs : reg::RegEntityBundle {
    REG_BUNDLE(ViewRegs);
    REG(DATA, std::uint32_t, reg::at(0).array(reg::dims(Words), reg::strides(4)));
};

template <unsigned Words>
struct ViewLayout : reg::Bundle {
    REG_BUNDLE(ViewLayout);
    REG_ENTITY(core, ViewRegs<Words>);
    REG_LAYOUT([&] {
        auto window = reg::view("view", Words * 4).map(core);
        auto space = reg::address_space("space").map(window, 0);
        if (view_alias)
            return space.map(window, Words * 4);
        return space;
    });
};

template <class Registers>
void bind_read(Registers& registers, std::string_view mode, std::uint64_t& calls) {
    if (mode == "callback-info-read") {
        registers.on_read([&](std::uint32_t value, const reg::RegAccessInfo& info) {
            ++calls;
            return value ^ callback_xor ^ (std::uint32_t(info.address) >> 2)
                ^ (std::uint32_t(info.stored_before) >> 16);
        });
    } else if (mode == "callback-read") {
        registers.on_read([&](std::uint32_t value, const auto&) {
            ++calls;
            return value ^ callback_xor;
        });
    }
}

template <unsigned Words>
void run_view(std::string_view mode, std::uint64_t start) {
    unsigned bytes = Words * 4;
    view_alias = mode == "alias-read";
    std::uint64_t callbacks = 0;
    reg::RegisterBank<ViewLayout<Words>> bank(reg::space(bytes * 2).name("bench"));
    set_info_logger(bank.map(), mode);
    bind_read(bank->core.DATA, mode, callbacks);
    bank.finish();
    measure(mode, bank.map(), bank->core.DATA, Words, view_alias ? bytes : 0,
            thread_ns() - start, callbacks);
}

REG_ACCESS_FIELD(BenchVfRoute, std::uint32_t);
struct VfLayout : reg::Bundle {
    REG_BUNDLE(VfLayout);
    REG_REPEAT_ENTITY(vf, ViewRegs<vf_words>, vf_routes.size());
    REG_LAYOUT([&] {
        auto space = reg::view("root", vf_words * 4 * vf_routes.size())
            .map_repeat("VF", 0, reg::repeat(vf_routes.size()).stride(vf_words * 4), [&](auto i) {
                return reg::view("VF_REGS", vf_words * 4)
                    .identity(1)
                    .using_resolver(BenchVfRoute)
                    .map(vf[i]);
            });
        return reg::address_space("space").map(space, 0);
    });
};

template <class Vfs>
struct VfRegisters {
    Vfs& vfs;
    auto at(unsigned slot) {
        return vfs[slot / vf_words].DATA.at(slot % vf_words);
    }
};

void run_vf(std::uint64_t start) {
    constexpr unsigned words = vf_words * vf_routes.size();
    reg::RegisterBank<VfLayout> bank(reg::space(words * 8).name("bench"));
    std::uint64_t requests = 0;
    bank.map().set_identity_resolver(BenchVfRoute, [&](const auto& request) {
        ++requests;
        return vf_routes.at(request.request_id);
    });
    bank.finish();
    VfRegisters registers{bank->vf};
    measure("vf-remap-read", bank.map(), registers, words, 0, thread_ns() - start, 0);
    if (requests != operations + trace_len)
        throw std::runtime_error("identity resolver count mismatch");
}
}

int main(int argc, char** argv) {
    if (argc != 2 && argc != 3)
        return 2;
    std::string_view mode(argv[1]);
    const auto start = thread_ns();
    std::uint64_t callbacks = 0;
    if (argc == 3 && std::string_view(argv[2]) == "view") {
        if (mode == "vf-remap-read")
            run_vf(start);
        else if (mode == "large-read")
            run_view<65536>(mode, start);
        else
            run_view<1024>(mode, start);
        return 0;
    }
    unsigned words = mode == "large-read" ? 65536 : 1024;
    unsigned bytes = words * 4, base = mode == "alias-read" ? bytes : 0;
    reg::RegisterMap map(2 * bytes, "bench");
    set_info_logger(map, mode);
    auto registers = map.create_reg<std::uint32_t>(
        0, "DATA", reg::at(0).array(reg::dims(words), reg::strides(4)));
#ifndef REGFW_COMPARISON_SYNC
    if (base)
        map.map_alias_window(base, 0, bytes);
#else
    if (base)
        throw std::runtime_error("sync uses AddressView for mirrors");
#endif
    bind_read(registers, mode, callbacks);
    map.finalize();
    measure(mode, map, registers, words, base, thread_ns() - start, callbacks);
}
