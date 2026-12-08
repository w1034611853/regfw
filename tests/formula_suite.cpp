#include <regfw/regfw.hpp>
#include <stdexcept>
#include <string>
#include <cstdio>
#include <iostream>

#define CHECK(...)                                                                                 \
    do {                                                                                           \
        if (!(__VA_ARGS__))                                                                        \
            throw std::runtime_error(std::string("line ") + std::to_string(__LINE__) + ": " +      \
                                     #__VA_ARGS__);                                                \
    } while (false)

namespace test_formula_diff {
// Formula backend differential: the battery layout below is compiled twice --
// the formula decoder and the dynamic view compiler -- and must be
// indistinguishable at run time:
//   * identical MMIO results, callback parameters, access-group mapping,
//     identity redirects, snapshots (including cross-backend load of
//     partially completed wide transactions), reset and layout reports.
REG_ACCESS_FIELD(Route, std::uint32_t);

namespace {
constexpr std::uint64_t A = 0xff71f0000000ULL, B = 0xc100000000ULL, C = 0xc200000000ULL;
REG_ACCESS_FIELD(Logical, std::uint32_t);
REG_ACCESS_FIELD(Physical, std::uint32_t);
REG_PRE_ACCESS(Gate);

// ---------------------------------------------------------------------------
// Compile-time decode differential.
// ---------------------------------------------------------------------------
// Battery layouts. Mode 0 = dynamic views, 2 = formula decoder.
// ---------------------------------------------------------------------------
// 1. Mixed widths, transactions, nonzero offsets, scalar fast paths.
struct BasicRegs : reg::RegEntityBundle {
    REG_BUNDLE(BasicRegs);
    REG(R8, std::uint8_t, reg::at(0));
    REG(R16, std::uint16_t, reg::at(4));
    REG(RW, std::uint32_t, reg::at(0x40));
    REG(MASK, std::uint32_t, reg::at(0x44).mask(0x00ff00ff));
    REG(W64, std::uint64_t, reg::at(0x80));
    REG(BIG, reg::u512, reg::at(0x100).transaction(reg::TransactionPolicy::LOW_TO_HIGH));
    REG(SLOW, std::uint32_t, reg::at(0x200).transaction(reg::TransactionPolicy::LOW_TO_HIGH));
    REG(WIDE2048, reg::u2048, reg::at(0x300).transaction(reg::TransactionPolicy::HIGH_TO_LOW));
};
// 2. Transposed 512-bit array (GET_GROUP shape, scaled down).
struct GetGroupRegs : reg::RegEntityBundle {
    REG_BUNDLE(GetGroupRegs);
    REG(GGCTL, std::uint32_t, reg::at(0));
    REG(GGSLOT, reg::u512, reg::at(0x1000).array(reg::dims(4, 8), reg::strides(0x20000, 0x100)));
};
// 3. Interleaved (non-monotone) 512-bit array.
struct InterleavedRegs : reg::RegEntityBundle {
    REG_BUNDLE(InterleavedRegs);
    REG(M, reg::u512, reg::at(0).array(reg::dims(2, 3), reg::strides(0x180, 0x100)));
};
// 4. Identity family + access-group mapping + pre_access (VF shape).
struct VfRegs : reg::RegEntityBundle {
    REG_BUNDLE(VfRegs);
    REG(TABLE, std::uint32_t, reg::at(0).array(reg::dims(2, 4), reg::strides(16, 4)));
    REG(RC, std::uint32_t, reg::at(0x3c).access(reg::rc));
    REG(STAT, std::uint32_t, reg::at(0x80).array(reg::dims(64), reg::strides(4)));
    REG_ACCESS_GROUP(MAP,
                     .members = {TABLE},
                     .coordinates = {{Logical, 1}},
                     .derive = {reg::map_index(Logical, Physical).using_resolver(Physical)});
};
struct SharedRegs : reg::RegEntityBundle {
    REG_BUNDLE(SharedRegs);
    REG(SHARED, std::uint32_t, reg::at(32));
};
// 5. Sparse strided arrays and holes.
struct SparseRegs : reg::RegEntityBundle {
    REG_BUNDLE(SparseRegs);
    REG(LUT, std::uint32_t, reg::at(0).array(reg::dims(16), reg::strides(0x100)));
    REG(TBL, std::uint32_t, reg::at(0x10).array(reg::dims(8, 2), reg::strides(4, 0x20)));
};

std::uint64_t random(std::uint64_t& x) {
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    return x;
}

template <int Mode>
struct Battery : reg::Bundle {
    REG_BUNDLE(Battery);
    REG_ENTITY(basic, BasicRegs, reg::entity().reset_scope({reg::ResetScope::Pf}));
    REG_ENTITY(get_group, GetGroupRegs);
    REG_ENTITY(inter, InterleavedRegs);
    REG_REPEAT_ENTITY(vf, VfRegs, 4, reg::entity().reset_per_instance(reg::ResetScope::Vf));
    REG_ENTITY(shared, SharedRegs, reg::entity().reset_scope({reg::ResetScope::Pf}));
    REG_ENTITY(sparse, SparseRegs);
    void configure_layout(reg::RegisterMap& map) {
        if constexpr (Mode == 0) {
            auto vfwin = [&](auto i) {
                return reg::view("VF", 0x200)
                    .identity(1)
                    .using_resolver(Route)
                    .using_pre_access(Gate)
                    .vf_to_pf()
                    .map(vf[i])
                    .map(shared);
            };
            reg::apply_layout(
                map,
                reg::address_space("BAT")
                    .map(reg::view("BASIC", 0x400).map(basic), A)
                    .map(reg::view("GG", 0x100000).map(get_group), B)
                    .map(reg::view("INTER", 0x400).map(inter), C)
                    .map(reg::view("SHARED_TOP", 0x40).map(shared),
                         A + 0x1000) // PF-shared multi-address alias
                    .map_repeat("VFS",
                                A + 0x100000,
                                reg::repeat(4).stride(0x400),
                                [&](auto i) {
                                    return vfwin(i);
                                })
                    .map_repeat("VFS2",
                                B + 0x100000,
                                reg::repeat(4).stride(0x1000),
                                [&](auto i) {
                                    return vfwin(i);
                                }) // ACC-style second stride family
                    .map(reg::view("SPARSE", 0x1000).map(sparse).reserve(0x804, 0xF8), C + 0x1000));
        } else {
            auto composed = [] {
                auto vfwin = [&](auto i) {
                    return reg::static_view("VF", 0x200)
                        .identity(1)
                        .using_resolver(Route)
                        .using_pre_access(Gate)
                        .vf_to_pf()
                        .map(reg::target<&Battery::vf>().at(i))
                        .map(reg::target<&Battery::shared>());
                };
                return reg::static_address_space("BAT")
                    .map(reg::static_view("BASIC", 0x400).map(reg::target<&Battery::basic>()), A)
                    .map(reg::static_view("GG", 0x100000).map(reg::target<&Battery::get_group>()),
                         B)
                    .map(reg::static_view("INTER", 0x400).map(reg::target<&Battery::inter>()), C)
                    .map(reg::static_view("SHARED_TOP", 0x40).map(reg::target<&Battery::shared>()),
                         A + 0x1000)
                    .map_repeat("VFS", A + 0x100000, reg::repeat(4).stride(0x400), vfwin)
                    .map_repeat("VFS2", B + 0x100000, reg::repeat(4).stride(0x1000), vfwin)
                    .map(reg::static_view("SPARSE", 0x1000)
                             .map(reg::target<&Battery::sparse>())
                             .reserve(0x804, 0xF8),
                         C + 0x1000);
            };
            static const auto plan = reg::detail::build_formula_layout_runtime<Battery, composed>();
            reg::detail::install_formula_layout(map, this, plan.view());
        }
    }
};


// ---------------------------------------------------------------------------
// Runtime differential.
// ---------------------------------------------------------------------------
void run_battery() {
    reg::RegisterBank<Battery<0>> dynamic(reg::space().name("BAT"));
    reg::RegisterBank<Battery<2>> formula(reg::space().name("BAT"));
    unsigned shift = 1;
    auto setup = [&](auto& bank) {
        bank.map().set_identity_resolver(Route, [&](const auto& r) {
            return (r.request_id + shift) % 4;
        });
        bank.map().set_access_resolver(Physical, [&](const auto& i) {
            return (i.index_as(Logical) + shift + i.resolved_id()) % 4;
        });
        bank.map().set_pre_access(Gate, [&](const auto&) {});
        for (unsigned v = 0; v < 4; ++v) {
            bank->vf[v].RC.on_read([](auto value, const auto&) {
                return value ^ 0x5a5au;
            });
        }
        bank.finish();
    };
    setup(dynamic);
    setup(formula);
    CHECK(dynamic.map().layout_warnings().size() == formula.map().layout_warnings().size());
    // Deterministic probe set: every mapped word of each region plus holes,
    // boundaries, unaligned and crossing accesses.
    std::vector<std::pair<std::uint64_t, std::uint64_t>> ranges{{A, A + 0x400},
                                                                {B, B + 0x200},
                                                                {B + 0x1000, B + 0x1400},
                                                                {C, C + 0x400},
                                                                {A + 0x1000, A + 0x1040},
                                                                {A + 0x100000, A + 0x100200},
                                                                {A + 0x101000, A + 0x101040},
                                                                {B + 0x100000, B + 0x100200},
                                                                {B + 0x103000, B + 0x103040},
                                                                {C + 0x1000, C + 0x1100},
                                                                {C + 0x10800, C + 0x10900},
                                                                {A - 0x100, A},
                                                                {A + 0x400, A + 0x500},
                                                                {B + 0x200, B + 0x1000},
                                                                {C + 0x400, C + 0x800}};
    std::uint64_t seed = 0x9e3779b97f4a7c15ULL;
    auto probe = [&](std::uint64_t address, unsigned size, reg::RegTransactionKind kind) {
        const auto value =
            kind == reg::RegTransactionKind::Write ? std::uint32_t(random(seed)) : 0u;
        auto w_dyn = dynamic.map().try_mmio_write_sized(address, value, size);
        auto w_for = formula.map().try_mmio_write_sized(address, value, size);
        if (w_dyn.result != w_for.result)
            std::fprintf(stderr,
                         "write mismatch addr=%llx size=%u: dyn=%d for=%d\n",
                         (unsigned long long)address,
                         size,
                         (int)w_dyn.result,
                         (int)w_for.result);
        CHECK(w_dyn.result == w_for.result);
        auto r_dyn = dynamic.map().try_mmio_read_sized(address, size);
        auto r_for = formula.map().try_mmio_read_sized(address, size);
        if (r_dyn.result != r_for.result)
            std::fprintf(stderr,
                         "read result mismatch addr=%llx size=%u: dyn=%d for=%d\n",
                         (unsigned long long)address,
                         size,
                         (int)r_dyn.result,
                         (int)r_for.result);
        if (r_dyn.value != r_for.value)
            std::fprintf(stderr,
                         "read value mismatch addr=%llx size=%u: dyn=%llx for=%llx\n",
                         (unsigned long long)address,
                         size,
                         (unsigned long long)r_dyn.value,
                         (unsigned long long)r_for.value);
        CHECK(r_dyn.result == r_for.result);
        CHECK(r_dyn.value == r_for.value);
    };
    for (const auto& [base, end] : ranges) {
        for (auto address = base; address < end; address += 4)
            for (unsigned size : {1, 2, 4, 8})
                if (!(address & (size - 1)))
                    probe(address, size, reg::RegTransactionKind::Read);
    }
    // Random mixed traffic with changing identity shift.
    for (unsigned k = 0; k < 20000; ++k) {
        auto x = random(seed);
        shift = (x >> 60) % 4;
        const auto region = x % 10;
        std::uint64_t base = A;
        std::uint64_t span = 0x400;
        switch (region) {
            case 0:
                base = A;
                span = 0x400;
                break;
            case 1:
                base = B;
                span = 0x200;
                break;
            case 2:
                base = B + 0x1000;
                span = 0x400;
                break;
            case 3:
                base = C;
                span = 0x400;
                break;
            case 4:
                base = A + 0x1000;
                span = 0x40;
                break;
            case 5:
                base = A + 0x100000 + (x % 4) * 0x400;
                span = 0x100;
                break;
            case 6:
                base = A + 0x101000 + (x % 4) * 0x400;
                span = 0x40;
                break;
            case 7:
                base = B + 0x100000 + (x % 4) * 0x1000;
                span = 0x100;
                break;
            case 8:
                base = B + 0x103000 + (x % 4) * 0x1000;
                span = 0x40;
                break;
            default:
                base = C + 0x1000;
                span = 0x100;
                break;
        }
        const unsigned width = 1u << ((x >> 8) % 4);
        const auto address = base + ((x >> 12) % span & ~(std::uint64_t)(width - 1));
        probe(
            address, width, x % 2 ? reg::RegTransactionKind::Write : reg::RegTransactionKind::Read);
    }
    // Wide register transaction beats: identical staged reads/writes.
    auto beats = [&](std::uint64_t address, unsigned size, bool write, std::uint32_t value) {
        auto one = [&](auto& map) {
            return write ? map.try_mmio_write_sized(address, value, size).result
                         : map.try_mmio_read_sized(address, size).result;
        };
        const auto r_dyn = one(dynamic.map()), r_for = one(formula.map());
        CHECK(r_dyn == r_for);
    };
    for (unsigned lane = 0; lane < 8; ++lane)
        beats(A + 0x100 + lane * 8, 8, false, 0);
    for (unsigned lane = 0; lane < 8; ++lane)
        beats(A + 0x100 + lane * 8, 8, true, 0xdeadbeef + lane);
    for (unsigned lane = 0; lane < 8; lane += 2)
        beats(A + 0x100 + lane * 8, 8, false, 0);
    for (unsigned word = 0; word < 64; ++word)
        beats(A + 0x300 + word * 4, 4, true, word * 0x01010101u);
    for (unsigned word = 64; word-- > 0;)
        beats(A + 0x300 + word * 4, 4, false, 0);
    // Snapshot equality and cross-backend restore, including staged traffic.
    beats(A + 0x100, 8, true, 0xcafebabe);        // partially staged BIG write
    beats(A + 0x300 + 0x40, 4, true, 0x12345678); // partially staged HUGE write
    const auto snap0 = dynamic.save(), snap2 = formula.save();
    CHECK(snap0 == snap2);
    dynamic.load(snap2); // dynamic restore from formula snapshot
    const auto again = formula.save();
    CHECK(again == snap2);
    CHECK(dynamic.save() == snap2);
    // After restore, behavior still matches.
    probe(A + 0x40, 4, reg::RegTransactionKind::Read);
    probe(B + 0x1000, 4, reg::RegTransactionKind::Write);
    // Reset equivalence.
    dynamic.reset();
    formula.reset();
    CHECK(dynamic.save() == formula.save());
}
} // namespace

int run() {
    run_battery();
    return 0;
}
} // namespace test_formula_diff

namespace test_formula_fastpaths {
// Prepared dispatch coverage for array shapes, callback bindings, overlapping
// scopes, identity redirection and shared View tables.
namespace {

// ---- shapes under test -----------------------------------------------------
struct Shapes : reg::RegEntityBundle {
    REG_BUNDLE(Shapes);
    REG(DENSE, std::uint32_t, reg::at(0x10).array(reg::dims(16), reg::strides(4)));
    REG(STRIDED, std::uint32_t, reg::at(0x100).array(reg::dims(8), reg::strides(0x10)));
    REG(INTER2, std::uint32_t, reg::at(0x200).array(reg::dims(2, 3), reg::strides(0x180, 0x100)));
    REG(LADDER,
        std::uint32_t,
        reg::at(0x1000).array(reg::dims(3, 2, 3), reg::strides(0x800, 0x180, 0x100)));
    REG(HOLES, std::uint32_t, reg::at(0x2400).array(reg::dims(4), reg::strides(0x14)));
    REG(WIDE, std::uint64_t, reg::at(0x2500).array(reg::dims(4), reg::strides(8)));
};
struct DynLayout : reg::Bundle {
    REG_BUNDLE(DynLayout);
    REG_ENTITY(shapes, Shapes);
    REG_LAYOUT([&] {
        return reg::address_space("DYN").map(reg::view("V", 0x3000).map(shapes), 0);
    });
};
struct StaticLayout : reg::Bundle {
    REG_BUNDLE(StaticLayout);
    REG_ENTITY(shapes, Shapes);
    static constexpr auto factory = [] {
        namespace reg = ::reg::compiled;
        return reg::address_space("STA").map(
            reg::view("V", 0x3000).map(reg::target<&StaticLayout::shapes>()), 0);
    };
    REG_LAYOUT([](auto layout) {
        namespace reg = ::reg::compiled;
        return reg::address_space("STA").map(reg::view("V", 0x3000).map(layout.shapes), 0);
    });
};

void table_kinds() {
    const auto plan =
        reg::detail::build_formula_layout_runtime<StaticLayout, StaticLayout::factory>();
    for (const auto base : {0x200u, 0x1000u}) {
        auto mount = std::find_if(plan.mounts.begin(), plan.mounts.end(), [&](const auto& m) {
            return m.base == base;
        });
        CHECK(mount != plan.mounts.end());
        const auto& array = plan.arrays[mount->array];
        CHECK(array.kind == reg::detail::FormulaDecodeKind::Table);
        CHECK(array.sparse.size() == array.count);
    }
}

template <class L>
void exercise_geometry() {
    reg::RegisterBank<L> bank(reg::space(0x3000).name("FP").finalize());
    auto& map = bank.map();
    // dense
    for (unsigned i = 0; i < 16; ++i)
        map.mmio_write(0x10 + 4 * i, 0x1000 + i);
    for (unsigned i = 0; i < 16; ++i)
        CHECK(map.mmio_read(0x10 + 4 * i) == 0x1000 + i);
    // strided
    for (unsigned i = 0; i < 8; ++i)
        map.mmio_write(0x100 + 0x10 * i, 0x2000 + i);
    for (unsigned i = 0; i < 8; ++i)
        CHECK(map.mmio_read(0x100 + 0x10 * i) == 0x2000 + i);
    // rank-2 interleaved: element (i,j) at 0x200+i*0x180+j*0x100
    for (unsigned i = 0; i < 2; ++i)
        for (unsigned j = 0; j < 3; ++j)
            map.mmio_write(0x200 + i * 0x180 + j * 0x100, 0x3000 + i * 3 + j);
    for (unsigned i = 0; i < 2; ++i)
        for (unsigned j = 0; j < 3; ++j)
            CHECK(map.mmio_read(0x200 + i * 0x180 + j * 0x100) == 0x3000 + i * 3 + j);
    CHECK(bank->shapes.INTER2.at(1, 1) == 0x3000 + 4);
    // rank-3: interleaved pair under a super-increasing ladder axis
    for (unsigned k = 0; k < 3; ++k)
        for (unsigned i = 0; i < 2; ++i)
            for (unsigned j = 0; j < 3; ++j)
                map.mmio_write(0x1000 + k * 0x800 + i * 0x180 + j * 0x100,
                               0x4000 + k * 6 + i * 3 + j);
    for (unsigned k = 0; k < 3; ++k)
        for (unsigned i = 0; i < 2; ++i)
            for (unsigned j = 0; j < 3; ++j)
                CHECK(map.mmio_read(0x1000 + k * 0x800 + i * 0x180 + j * 0x100) ==
                      0x4000 + k * 6 + i * 3 + j);
    CHECK(bank->shapes.LADDER.at(2, 1, 2) == 0x4000 + 2 * 6 + 1 * 3 + 2);
    // holes must decode to nothing: failed reads return the invalid marker
    const auto invalid = reg::INVALID_READ_VALUE & 0xffffffffu;
    for (std::uint64_t hole : {0x104ull, 0x204ull, 0x1004ull, 0x1114ull, 0x2404ull})
        CHECK(map.mmio_read(hole) == invalid);
    // non-power-of-two strided array
    for (unsigned i = 0; i < 4; ++i)
        map.mmio_write(0x2400 + 0x14 * i, 0x5000 + i);
    for (unsigned i = 0; i < 4; ++i)
        CHECK(map.mmio_read(0x2400 + 0x14 * i) == 0x5000 + i);
    CHECK(map.mmio_read(0x2404) == invalid);
    // 64-bit wide array: both words of every element
    for (unsigned i = 0; i < 4; ++i) {
        map.mmio_write(0x2500 + 8 * i, 0x6000 + i);
        map.mmio_write(0x2504 + 8 * i, 0x7000 + i);
    }
    for (unsigned i = 0; i < 4; ++i)
        CHECK(map.mmio_read(0x2500 + 8 * i) == 0x6000 + i &&
              map.mmio_read(0x2504 + 8 * i) == 0x7000 + i);
    // one 8-byte transaction reads the whole element
    CHECK(map.mmio_read_sized(0x2500, 8) == 0x700000006000ull);
}

// ---- dynamic execution eligibility after finalize -------------------------
struct PreparedRegs : reg::RegEntityBundle {
    REG_BUNDLE(PreparedRegs);
    REG(A, std::uint32_t, reg::at(0));
    REG(B, std::uint32_t, reg::at(4));
    REG_SCHEMA(&PreparedRegs::A, &PreparedRegs::B);
};
struct PreparedLayout : reg::Bundle {
    REG_BUNDLE(PreparedLayout);
    REG_ENTITY(r, PreparedRegs);
    REG_LAYOUT([&] {
        return reg::address_space("PREPARED").map(reg::view("V", 8).map(r), 0);
    });
};

void prepared_dispatch_bindings() {
    reg::RegisterBank<PreparedLayout> bank(reg::space(8).name("PREPARED").finalize());
    auto& map = bank.map();
    bank->r.A.ref() = 0x11;
    bank->r.B.ref() = 0x22;
    // Exercise repeated direct decodes while the node is plain.
    for (int round = 0; round < 3; ++round) {
        CHECK(map.mmio_read(0) == (round ? 0x33 : 0x11));
        CHECK(map.mmio_read(4) == 0x22);
        map.mmio_write(0, 0x33);
        CHECK(bank->r.A.ref() == 0x33);
    }
    // Callbacks configured before finish participate in prepared dispatch.
    reg::RegisterBank<PreparedLayout> hooked(reg::space(8).name("PREPARED"));
    unsigned reads = 0, writes = 0;
    hooked->r.A.on_read([&](std::uint32_t value, const reg::RegAccessInfo&) {
        ++reads;
        return value ^ 0xff;
    });
    hooked->r.B.on_write([&](const reg::RegAccessInfo&) {
        ++writes;
    });
    hooked.finish();
    hooked->r.A.ref() = 0x33;
    CHECK(hooked.map().mmio_read(0) == (0x33u ^ 0xffu) && reads == 1);
    CHECK(hooked.map().mmio_write(4, 0x44).success());
    CHECK(hooked->r.B.ref() == 0x44 && writes == 1);
    // Another fresh bank: plain reads work again end-to-end
    reg::RegisterBank<PreparedLayout> bank2(reg::space(8).name("PREPARED").finalize());
    bank2->r.A.ref() = 0x55;
    for (int i = 0; i < 5; ++i)
        CHECK(bank2.map().mmio_read(0) == 0x55);
}

// ---- scope comparison with unequal chain depths -----------------------------
struct Inner : reg::RegEntityBundle {
    REG_BUNDLE(Inner);
    REG(X, std::uint32_t, reg::at(0));
    REG_SCHEMA(&Inner::X);
};
struct OverlapLayout : reg::Bundle {
    REG_BUNDLE(OverlapLayout);
    REG_ENTITY(low, Inner);
    REG_ENTITY(high, Inner);
    REG_LAYOUT([&] {
        return reg::address_space("OVR")
            .map(reg::view("LOW", 0x10).map(low), 0)
            .map(reg::view("HIGH", 0x10)
                     .map(reg::view("WRAP", 0x10)
                              .map(reg::view("DEEPER", 0x10)
                                       .map(reg::view("INNER", 0x10).map(high)))),
                 0,
                 10);
    });
};
void scope_depth_priority() {
    reg::RegisterBank<OverlapLayout> bank(reg::space(0x10).name("OVR").finalize());
    auto& map = bank.map();
    // The 0.35.0 compare() indexed one chain with the other's length and
    // could treat these as same-priority; the higher-priority deeper scope
    // must win the overlapping bytes.
    map.mmio_write(0, 0x77);
    CHECK(bank->high.X.ref() == 0x77);
    CHECK(bank->low.X.ref() == 0);
    CHECK(map.mmio_read(0) == 0x77);
}

REG_ACCESS_FIELD(TableRoute, std::uint32_t);
REG_ACCESS_FIELD(TableLogical, std::uint32_t);
REG_ACCESS_FIELD(TablePhysical, std::uint32_t);
REG_PRE_ACCESS(TableCheck);
struct RoutedTable : reg::RegEntityBundle {
    REG_BUNDLE(RoutedTable);
    REG(DATA,
        std::uint32_t,
        reg::at(0x40).array(reg::dims(4, 32), reg::strides(0xa0, 4)).mask(0x00ff00ff));
    REG_ACCESS_GROUP(
        INDEX,
        .members = {DATA},
        .coordinates = {{TableLogical, 1}},
        .derive = {reg::map_index(TableLogical, TablePhysical).using_resolver(TablePhysical)});
};
struct RoutedOverlay : reg::RegEntityBundle {
    REG_BUNDLE(RoutedOverlay);
    REG(STATUS, std::uint32_t, reg::at(0).access(reg::w1c).reset(0xffff));
};
struct Ordinary : reg::RegEntityBundle {
    REG_BUNDLE(Ordinary);
    REG(DATA, std::uint32_t, reg::at(0).array(reg::dims(64), reg::strides(4)));
};
struct Status : reg::RegEntityBundle {
    REG_BUNDLE(Status);
    REG(DATA, std::uint32_t, reg::at(0).array(reg::dims(64), reg::strides(4)).access(reg::w1c));
};
struct MixedBanks : reg::Bundle {
    REG_BUNDLE(MixedBanks);
    REG_ENTITY(ordinary, Ordinary);
    REG_ENTITY(status, Status);
    REG_LAYOUT([&] {
        return reg::address_space("MIXED").map_repeat(
            "VF", 0, reg::repeat(2).stride(0x100), [&](auto i) {
                auto v = reg::view("V", 0x100).identity(19).using_resolver(TableRoute);
                return v.map(i ? status.DATA : ordinary.DATA);
            });
    });
};
void redirected_behavior(bool finished) {
    reg::RegisterBank<MixedBanks> bank(reg::space(0x200));
    unsigned selected = 0, routes = 0;
    bank.map().set_identity_resolver(TableRoute, [&](const auto&) {
        ++routes;
        return selected;
    });
    if (finished)
        bank.finish();
    // Both VFs have identical offsets, array shape and storage width. Only
    // the selected destination determines the actual write behavior.
    CHECK(bank.map().mmio_write(4, 0xff).success() && bank->ordinary.DATA.at(1) == 0xff);
    selected = 1;
    bank->status.DATA.at(1).ref() = 0xffff;
    CHECK(bank.map().mmio_write(4, 0xf0).success() && bank->status.DATA.at(1) == 0xff0f);
    CHECK(bank.map().mmio_read(4) == 0xff0f && bank->ordinary.DATA.at(1) == 0xff && routes == 3);
}
template <bool Overlay>
struct RoutedLayout : reg::Bundle {
    REG_BUNDLE(RoutedLayout);
    REG_REPEAT_ENTITY(vf, RoutedTable, 3);
    REG_ENTITY(overlay, RoutedOverlay);
    REG_LAYOUT([&] {
        auto root = reg::view("ROUTES", 0x2000)
                        .map_repeat("VF", 0, reg::repeat(3).stride(0x600), [&](auto i) {
                            auto v = reg::view("VF_REGS", 0x600)
                                         .map(vf[i])
                                         .identity(19)
                                         .using_resolver(TableRoute)
                                         .using_pre_access(TableCheck);
                            return v;
                        });
        if constexpr (Overlay)
            root = root.map(reg::view("OVERLAY", 4).map(overlay), 0x650, 10)
                       .map(reg::view("RESERVED", 4).reserve(0, 4), 0xc54, 10);
        return reg::address_space("TABLE_ROUTE")
            .map(root, 0xc100000000ULL)
            .map(root, 0xff7100000000ULL)
            .map(root.read_only_ignore_writes(), 0xc200000000ULL);
    });
};
void check_routed_info(const reg::RegAccessInfo& a, const reg::RegAccessInfo& b) {
    CHECK(a.kind == b.kind && a.address == b.address &&
          a.alias_resolved_address == b.alias_resolved_address &&
          a.resolved_address == b.resolved_address && a.size == b.size &&
          a.internal_byte_offset == b.internal_byte_offset &&
          a.register_width_bits == b.register_width_bits && !a.wide_values && !b.wide_values);
    CHECK(a.request_index == b.request_index && a.index == b.index && a.raw_data == b.raw_data &&
          a.bus_data == b.bus_data && a.bus_mask == b.bus_mask &&
          a.stored_before == b.stored_before && a.stored_after == b.stored_after);
    CHECK(a.route == b.route && a.source_instance == b.source_instance &&
          a.request_identity == b.request_identity && a.resolved_identity == b.resolved_identity &&
          a.identity_domain == b.identity_domain && a.identity_mode == b.identity_mode &&
          a.identity_source == b.identity_source && a.is_alias == b.is_alias &&
          a.view_path == b.view_path && a.access_group == b.access_group);
    const auto& pa = a.alias_access_policy;
    const auto& pb = b.alias_access_policy;
    CHECK(pa.allow_read == pb.allow_read && pa.allow_write == pb.allow_write &&
          pa.denied_read == pb.denied_read && pa.denied_write == pb.denied_write);
    CHECK(a.index_as(TableLogical) == b.index_as(TableLogical) &&
          a.mapped_as(TablePhysical) == b.mapped_as(TablePhysical));
}
template <bool Overlay>
void routed_tables() {
    reg::RegisterBank<RoutedLayout<Overlay>> fast(reg::space().name("TABLE_ROUTE"));
    reg::RegisterBank<RoutedLayout<Overlay>> generic(reg::space().name("TABLE_ROUTE"));
    unsigned shift = 1, fast_hooks = 0, generic_hooks = 0, routes = 0;
    reg::RegAccessInfo fast_info, generic_info;
    auto bind = [&](auto& bank, unsigned& hooks, reg::RegAccessInfo& saved) {
        bank.map().set_identity_resolver(TableRoute, [&](const auto& r) {
            ++routes;
            return (r.request_id + shift) % 3;
        });
        auto convert = [&](std::uint32_t vf, reg::RegData logical) {
            return (vf + logical + shift) % 32;
        };
        if (&bank == &fast)
            bank.map().set_access_resolver(TablePhysical, convert);
        else
            bank.map().set_access_resolver(TablePhysical, [convert](const reg::RegAccessInfo& i) {
                return convert(i.resolved_id(), i.index_as(TableLogical));
            });
        bank.map().set_pre_access(TableCheck, [&hooks, &saved](const reg::RegAccessInfo& i) {
            ++hooks;
            saved = i;
        });
    };
    bind(fast, fast_hooks, fast_info);
    bind(generic, generic_hooks, generic_info);
    fast.finish();
    // Independent expectations cover dense-table holes and trimmed bounds.
    for (auto* bank : {&fast, &generic}) {
        const auto base = 0xc100000000ULL;
        if constexpr (Overlay) {
            // VF0's plain table word redirects to a higher-priority W1C register in VF1.
            const auto before = routes;
            CHECK(bank->map().mmio_write(base + 0x50, 0xf0).success());
            CHECK((*bank)->overlay.STATUS.ref() == 0xff0f);
            CHECK(bank->map().mmio_read(base + 0x50) == 0xff0f && routes == before + 2);
        }
        CHECK(bank->map().mmio_write(base + 0x40, 0x12345678).success());
        CHECK((*bank)->vf[1].DATA.at(0, 2) == 0x00340078);
        CHECK(bank->map().mmio_read(base + 0x40) == 0x00340078);
        for (const auto hole : {0x30u, 0xc0u, 0x2a0u})
            CHECK(bank->map().try_mmio_read_sized(base + hole, 4).result ==
                  reg::RegMemTxResult::DecodeError);
        CHECK(bank->map().mmio_write(0xc200000040ULL, 0).result == reg::RegMemTxResult::Ignored);
        CHECK((*bank)->vf[1].DATA.at(0, 2) == 0x00340078);
    }
    // The generic bank keeps the full resolver/permission/overlay decoder.
    auto check_hooks = [&] {
        CHECK(fast_hooks == generic_hooks);
        if (fast_hooks)
            check_routed_info(fast_info, generic_info);
    };
    for (shift = 0; shift < 3; ++shift)
        for (const auto base : {0xc100000000ULL, 0xff7100000000ULL, 0xc200000000ULL})
            for (unsigned vf = 0; vf < 3; ++vf)
                for (unsigned offset = 0; offset < 0x300; offset += 4) {
                    const auto address = base + vf * 0x600 + offset;
                    const auto data = 0x12340000u + offset + vf;
                    auto a = fast.map().mmio_write(address, data);
                    auto b = generic.map().mmio_write(address, data);
                    CHECK(a.result == b.result);
                    check_hooks();
                    auto x = fast.map().try_mmio_read_sized(address, 4);
                    auto y = generic.map().try_mmio_read_sized(address, 4);
                    CHECK(x.result == y.result && x.value == y.value);
                    check_hooks();
                }
    CHECK(fast.save() == generic.save());
}

} // namespace
int run() try {
    exercise_geometry<DynLayout>();
    table_kinds();
    exercise_geometry<StaticLayout>();
    prepared_dispatch_bindings();
    scope_depth_priority();
    redirected_behavior(false);
    redirected_behavior(true);
    routed_tables<false>();
    routed_tables<true>();
    std::cout
        << "PASS: fast-path caches under dynamic callbacks/borrow, unequal-depth scope priority, "
           "dynamic+static patterns (dense/strided/interleaved tables/holes/wide)\n";
           return 0;
} catch (const std::exception& e) {
    std::cerr << "FAIL: " << e.what() << '\n';
    return 1;
}
} // namespace test_formula_fastpaths

namespace test_formula_geometry {
// Regression coverage for formula-layout geometry validation:
//  - overlapping view bounding boxes whose absolute register bytes are disjoint
//  - a reserved run at a non-zero offset must not be truncated to its size
namespace {
struct CoordA : reg::RegEntityBundle {
    REG_BUNDLE(CoordA);
    REG(A, std::uint32_t, reg::at(0).array(reg::dims(4), reg::strides(0x100)));
    REG_SCHEMA(&CoordA::A);
};
struct CoordB : reg::RegEntityBundle {
    REG_BUNDLE(CoordB);
    REG(B, std::uint32_t, reg::at(0).array(reg::dims(2), reg::strides(0x100)));
    REG_SCHEMA(&CoordB::B);
};
struct CoordLayout : reg::Bundle {
    REG_BUNDLE(CoordLayout);
    REG_ENTITY(a, CoordA);
    REG_ENTITY(b, CoordB);
    REG_LAYOUT([](auto layout) {
        namespace reg = ::reg::compiled;
        (void)layout;
        // A covers [0x000,0x304); B covers [0x0f0,0x1f4).  Their bounding boxes
        // overlap, but A{0,0x100,0x200,0x300}+4 and B{0xf0,0x1f0}+4 are disjoint.
        // The old validator compared per-mount-relative offsets and rejected this.
        return reg::address_space("COORD")
            .map(reg::view("A", 0x400).map(reg::target<&CoordLayout::a>()), 0)
            .map(reg::view("B", 0x200).map(reg::target<&CoordLayout::b>()), 0x0f0);
    });
};
struct ReserveRegs : reg::RegEntityBundle {
    REG_BUNDLE(ReserveRegs);
    REG(TABLE, std::uint32_t, reg::at(0));
    REG_SCHEMA(&ReserveRegs::TABLE);
};
struct ReservePruneLayout : reg::Bundle {
    REG_BUNDLE(ReservePruneLayout);
    REG_ENTITY(a, CoordA);
    REG_ENTITY(b, CoordB);
    REG_LAYOUT([&] {
        // The first mount ends after the second. A reserve near its end must
        // not be pruned using only the immediately preceding mount's end.
        return reg::address_space("PRUNE")
            .map(reg::view("A", 0x400).map(a), 0)
            .map(reg::view("B", 0x200).map(b), 0xf0)
            .map(reg::view("RES", 4).reserve(0, 4), 0x300, 10)
            .map(reg::view("GAP", 4).reserve(0, 4), 0x304, 10);
    });
};
struct ReserveLayout : reg::Bundle {
    REG_BUNDLE(ReserveLayout);
    REG_ENTITY(regs, ReserveRegs);
    REG_LAYOUT([](auto layout) {
        namespace reg = ::reg::compiled;
        (void)layout;
        // Reserve [0x1100,0x3100) in absolute space, i.e. offset 0x100 inside a
        // view mounted at 0x1000.  The table at absolute 0x1000 is before it.
        // The old code used {offset,size} as an absolute interval, i.e. [0x100,0x2000),
        // and falsely rejected the table.
        return reg::address_space("RESV").map(
            reg::view("V", 0x4000).map(reg::target<&ReserveLayout::regs>()).reserve(0x100, 0x2000),
            0x1000);
    });
};
struct ShadowRegs : reg::RegEntityBundle {
    REG_BUNDLE(ShadowRegs);
    REG(HIDDEN, std::uint32_t, reg::at(0x100));
    REG(VISIBLE, std::uint32_t, reg::at(0x200));
    REG_SCHEMA(&ShadowRegs::HIDDEN, &ShadowRegs::VISIBLE);
};
struct ShadowLayout : reg::Bundle {
    REG_BUNDLE(ShadowLayout);
    REG_ENTITY(regs, ShadowRegs);
    REG_LAYOUT([](auto layout) {
        namespace reg = ::reg::compiled;
        (void)layout;
        // The reserved child has equal priority but is terminal; it must shadow the
        // register at the same bytes without rejecting the layout.
        return reg::address_space("SHADOW").map(
            reg::view("S", 0x400).map(reg::target<&ShadowLayout::regs>()).reserve(0x100, 0x100), 0);
    });
};

struct ConflictLayout : reg::Bundle {
    REG_BUNDLE(ConflictLayout);
    REG_ENTITY(regs, ShadowRegs);
    REG_LAYOUT([](auto layout) {
        namespace reg = ::reg::compiled;
        (void)layout;
        auto v = reg::view("V", 0x400).map(reg::target<&ConflictLayout::regs>());
        return reg::address_space("CONFLICT").map(v, 0).map(v, 0);
    });
};
template <bool Transposed>
struct GeometryRegs : reg::RegEntityBundle {
    REG_BUNDLE(GeometryRegs);
    REG(DATA,
        std::uint32_t,
        reg::at(0).array(reg::dims(4, 16), reg::strides(Transposed ? 4 : 64, Transposed ? 16 : 4)));
};
struct GeometryViews : reg::Bundle {
    REG_BUNDLE(GeometryViews);
    REG_ENTITY(a, GeometryRegs<false>);
    REG_ENTITY(b, GeometryRegs<true>);
    REG_ENTITY(c, GeometryRegs<false>);
    REG_LAYOUT([&] {
        return reg::address_space("GEOMETRY")
            .map(reg::view("A", 0x100).map(a), 0)
            .map(reg::view("B", 0x100).map(b), 0x1000)
            .map(reg::view("C", 0x100).map(c), 0x2000)
            .map(reg::view("ALIAS", 0x100).map(a), 0x3000);
    });
};
void check_shared_geometry() {
    reg::RegisterBank<GeometryViews> bank(reg::space(0x4000).finalize());
    for (unsigned row = 0; row < 4; ++row)
        for (unsigned col = 0; col < 16; ++col) {
            const auto linear = row * 16 + col;
            bank->a.DATA.at(row, col).ref() = 100 + linear;
            bank->b.DATA.at(row, col).ref() = 200 + linear;
            bank->c.DATA.at(row, col).ref() = 300 + linear;
        }
    for (unsigned row = 0; row < 4; ++row)
        for (unsigned col = 0; col < 16; ++col) {
            const auto linear = row * 16 + col;
            CHECK(bank.map().mmio_read(linear * 4) == 100 + linear);
            CHECK(bank.map().mmio_read(0x1000 + row * 4 + col * 16) == 200 + linear);
            CHECK(bank.map().mmio_read(0x2000 + linear * 4) == 300 + linear);
            CHECK(bank.map().mmio_read(0x3000 + linear * 4) == 100 + linear);
        }
}

// Each large leaf keeps its own prepared View. Sparse overlay holes must
// fall through, and reserves belonging to one VF/entrance must not mask another.
struct PartitionRegs : reg::RegEntityBundle {
    REG_BUNDLE(PartitionRegs);
    REG(DATA, std::uint32_t, reg::at(0).array(reg::dims(64), reg::strides(8)));
};
struct PartitionLayout : reg::Bundle {
    REG_BUNDLE(PartitionLayout);
    REG_REPEAT_ENTITY(vf, PartitionRegs, 3);
    REG_ENTITY(overlay, PartitionRegs);
    REG_LAYOUT([&] {
        auto root = reg::view("PARTITIONS", 0x3000)
                        .map_repeat("VF",
                                    0x1000,
                                    reg::repeat(3).stride(0x400),
                                    [&](auto i) {
                                        return reg::view("REGS", 0x400).map(vf[i]);
                                    })
                        .map(reg::view("OVERLAY", 0x200).map(overlay), 0x1004, 10)
                        .map(reg::view("BLOCK_VF0", 4).reserve(0, 4), 0x1008, 20)
                        .map(reg::view("LOWER_VF1", 4).reserve(0, 4), 0x1410, -1)
                        .map(reg::view("BLOCK_VF2", 4).reserve(0, 4), 0x1818, 20);
        for (unsigned i = 0; i < 48; ++i)
            root = root.reserve(i * 8, 4);
        return reg::address_space("PARTITION_ROOT")
            .map(root, 0xc100000000ULL)
            .map(root, 0xff7100000000ULL);
    });
};
void check_partitioned_views() {
    reg::RegisterBank<PartitionLayout> bank(reg::space());
    bank.finish();
    for (const auto base : {0xc100000000ULL, 0xff7100000000ULL}) {
        for (unsigned vf = 0; vf < 3; ++vf)
            for (unsigned i = 0; i < 64; ++i) {
                const auto address = base + 0x1000 + vf * 0x400 + i * 8;
                const bool blocked = (vf == 0 && i == 1) || (vf == 2 && i == 3);
                const auto written = bank.map().mmio_write(address, vf * 1000 + i + 1);
                const auto read = bank.map().try_mmio_read_sized(address, 4);
                CHECK(written.result ==
                      (blocked ? reg::RegMemTxResult::DecodeError : reg::RegMemTxResult::Ok));
                CHECK(read.result == written.result);
                if (!blocked)
                    CHECK(read.value == vf * 1000 + i + 1);
                // The high-priority overlay occupies only VF0's odd words.
                const auto hole = address + 4;
                if (vf == 0) {
                    CHECK(bank.map().mmio_write(hole, 0x8000 + i).success());
                    CHECK(bank->overlay.DATA.at(i).ref() == 0x8000 + i);
                } else
                    CHECK(bank.map().try_mmio_read_sized(hole, 4).result ==
                          reg::RegMemTxResult::DecodeError);
            }
        for (const auto offset : {0u, 0x17fcu, 0x1a00u, 0x2ffcu, 0x3000u})
            CHECK(bank.map().try_mmio_read_sized(base + offset, 4).result ==
                  reg::RegMemTxResult::DecodeError);
    }
    CHECK(bank->vf[0].DATA.at(1).ref() == 0 && bank->vf[2].DATA.at(3).ref() == 0);
    CHECK(bank.map().describe_layout(reg::LayoutDetail::Full).find("PARTITIONS") !=
          std::string::npos);
}

void check_coord() {
    reg::RegisterBank<CoordLayout> bank(reg::space(0x400).name("COORD"));
    bank->a.A.at(0).ref() = 0x11111111u;
    bank->a.A.at(1).ref() = 0x22222222u;
    bank->b.B.at(0).ref() = 0xa0a0a0a0u;
    bank->b.B.at(1).ref() = 0xb0b0b0b0u;
    CHECK(bank.map().mmio_read(0x000) == 0x11111111u);
    CHECK(bank.map().mmio_read(0x100) == 0x22222222u);
    CHECK(bank.map().mmio_read(0x0f0) == 0xa0a0a0a0u);
    CHECK(bank.map().mmio_read(0x1f0) == 0xb0b0b0b0u);
    CHECK(bank.map().mmio_write(0x100, 0x33333333u).success());
    CHECK(bank->a.A.at(1).ref() == 0x33333333u);
    auto d = bank.map().describe_layout(reg::LayoutDetail::Full);
    CHECK(d.find("COORD") != std::string::npos && d.find("A") != std::string::npos);
}
void check_reserve() {
    reg::RegisterBank<ReserveLayout> bank(reg::space(0x5000).name("RESV"));
    CHECK(bank.map().mmio_write(0x1000, 0x12345678u).success());
    CHECK(bank->regs.TABLE.ref() == 0x12345678u);
    CHECK(bank.map().mmio_read(0x1000) == 0x12345678u);
    // Reserved bytes still reject.
    CHECK(!bank.map().mmio_write(0x2800, 1u).success());
    CHECK(!bank.map().try_mmio_read_sized(0x2810, 4).success());
    CHECK(bank.map().describe_layout(reg::LayoutDetail::Full).find("RESV") != std::string::npos);
    reg::RegisterBank<ReservePruneLayout> pruned(reg::space(0x400).finalize());
    CHECK(pruned.map().mmio_write(0x200, 11).success());
    CHECK(pruned.map().mmio_write(0x1f0, 12).success());
    CHECK(pruned->a.A.at(2) == 11 && pruned->b.B.at(1) == 12);
    CHECK(!pruned.map().try_mmio_read_sized(0x300, 4).success());
    CHECK(pruned.map().layout_warnings().size() == 1);
}
void check_conflict() {
    bool rejected = false;
    try {
        reg::RegisterBank<ConflictLayout> bank(reg::space(0x400).name("CONFLICT"));
    } catch (const reg::Error& e) {
        rejected = std::string(e.what()).find("conflict") != std::string::npos;
    }
    CHECK(rejected);
}
void check_shadow() {
    reg::RegisterBank<ShadowLayout> bank(reg::space(0x400).name("SHADOW"));
    CHECK(bank.map().mmio_write(0x200, 0x55u).success());
    CHECK(bank->regs.VISIBLE.ref() == 0x55u);
    CHECK(!bank.map().try_mmio_read_sized(0x100, 4).success());
    CHECK(!bank.map().mmio_write(0x100, 1u).success());
    CHECK(bank->regs.HIDDEN.ref() == 0u);
}
} // namespace
int run() {
    try {
        check_coord();
        check_partitioned_views();
        check_shared_geometry();
        check_reserve();
        check_shadow();
        check_conflict();
        std::cout << "formula_geometry OK\n";
        return 0;
    } catch (const std::exception& e) {
        std::cerr << "formula_geometry failed: " << e.what() << "\n";
        return 1;
    }
}
} // namespace test_formula_geometry

namespace test_formula_regressions {
// Formula-only backend correctness regressions. Each case reproduces a bug
// discovered while reviewing 0.35.1 and must remain in the public test suite.


namespace {
struct TwoTables : reg::RegEntityBundle {
    REG_BUNDLE(TwoTables);
    REG(A, std::uint32_t, reg::at(0).array(reg::dims(3, 2, 2), reg::strides(128, 192, 300)));
    REG(B, std::uint32_t, reg::at(0x2000).array(reg::dims(3, 2, 2), reg::strides(128, 192, 304)));
    REG_SCHEMA(&TwoTables::A, &TwoTables::B);
};
struct TablesLayout : reg::Bundle {
    REG_BUNDLE(TablesLayout);
    REG_ENTITY(tables, TwoTables);
    REG_LAYOUT([&] {
        return reg::address_space("TABLES").map(reg::view("V", 0x3000).map(tables), 0);
    });
};

// PreparedAccessInfo must preserve variable-rank indices, not just i/j.
struct RankFourRegs : reg::RegEntityBundle {
    REG_BUNDLE(RankFourRegs);
    REG(DATA,
        std::uint32_t,
        reg::at(0).array(reg::dims(2, 2, 2, 2), reg::strides(0x1000, 0x400, 0x100, 4)));
    REG_SCHEMA(&RankFourRegs::DATA);
};
struct RankFourLayout : reg::Bundle {
    REG_BUNDLE(RankFourLayout);
    REG_ENTITY(regs, RankFourRegs);
    REG_LAYOUT([&] {
        return reg::address_space("RANK4").map(reg::view("V", 0x2000).map(regs), 0);
    });
};
void test_prepared_indices() {
    reg::RegisterBank<RankFourLayout> bank(reg::space(0x2000).name("RANK4"));
    auto& map = bank.map();
    std::array<std::uint32_t, 4> actual{};
    std::uint32_t rank = 0, callbacks = 0;
    bank->regs.DATA.on_write([&](const reg::RegAccessInfo& info) {
        rank = static_cast<std::uint32_t>(info.index.rank());
        for (std::size_t d = 0; d < info.index.coordinates().size() && d < actual.size(); ++d)
            actual[d] = info.index.coordinates()[d];
        ++callbacks;
    });
    bank.finish();
    for (std::uint32_t a = 0; a < 2; ++a)
        for (std::uint32_t b = 0; b < 2; ++b)
            for (std::uint32_t c = 0; c < 2; ++c)
                for (std::uint32_t d = 0; d < 2; ++d) {
                    const auto address = a * 0x1000 + b * 0x400 + c * 0x100 + d * 4;
                    CHECK(map.mmio_write(address, 0x100 + a * 8 + b * 4 + c * 2 + d).success());
                    CHECK(map.mmio_read(address) == 0x100 + a * 8 + b * 4 + c * 2 + d);
                    CHECK(rank == 4);
                    CHECK((actual == std::array<std::uint32_t, 4>{a, b, c, d}));
                }
    CHECK(callbacks == 16);
}

struct SparseRegs : reg::RegEntityBundle {
    REG_BUNDLE(SparseRegs);
    REG(X, std::uint32_t, reg::at(0).array(reg::dims(4), reg::strides(0x100)));
    REG_SCHEMA(&SparseRegs::X);
};
struct SingleReg : reg::RegEntityBundle {
    REG_BUNDLE(SingleReg);
    REG(Y, std::uint32_t, reg::at(0));
    REG_SCHEMA(&SingleReg::Y);
};
struct CollidingLayout : reg::Bundle {
    REG_BUNDLE(CollidingLayout);
    REG_ENTITY(a, SparseRegs);
    REG_ENTITY(b, SingleReg);
    REG_LAYOUT([&] {
        return reg::address_space("COLLIDE")
            .map(reg::view("VA", 0x400).map(a), 0)
            .map(reg::view("VB", 0x100).map(b), 0x100);
    });
};
// A higher-priority sparse mount has an address *hole* at 0x100. Two
// same-priority lower mounts collide inside that hole and must not escape
// conflict validation merely because the envelope winner is the sparse one.
struct SparseHighest : reg::RegEntityBundle {
    REG_BUNDLE(SparseHighest);
    REG(H, std::uint32_t, reg::at(0).array(reg::dims(2), reg::strides(0x200)));
    REG_SCHEMA(&SparseHighest::H);
};
struct HiddenConflictLayout : reg::Bundle {
    REG_BUNDLE(HiddenConflictLayout);
    REG_ENTITY(high, SparseHighest);
    REG_ENTITY(b, SingleReg);
    REG_ENTITY(c, SingleReg);
    REG_LAYOUT([&] {
        return reg::address_space("HIDDEN_CONFLICT")
            .map(reg::view("HIGH", 0x300).map(high), 0, 10)
            .map(reg::view("LOW1", 0x100).map(b), 0x100)
            .map(reg::view("LOW2", 0x100).map(c), 0x100);
    });
};
struct DisjointLayout : reg::Bundle {
    REG_BUNDLE(DisjointLayout);
    REG_ENTITY(a, SparseRegs);
    REG_ENTITY(b, SingleReg);
    REG_LAYOUT([&] {
        return reg::address_space("DISJOINT")
            .map(reg::view("VA", 0x400).map(a), 0)
            .map(reg::view("VB", 0x100).map(b), 0x0F0);
    });
};
// A wide register overlaps another declaration only at its *last* 4-byte
// lane. Validation must compare actual occupied byte intervals, not starts.
struct WideRegs : reg::RegEntityBundle {
    REG_BUNDLE(WideRegs);
    REG(W, reg::u512, reg::at(0));
    REG_SCHEMA(&WideRegs::W);
};
struct WideTailConflict : reg::Bundle {
    REG_BUNDLE(WideTailConflict);
    REG_ENTITY(a, WideRegs);
    REG_ENTITY(b, SingleReg);
    REG_LAYOUT([&] {
        return reg::address_space("WIDE_TAIL")
            .map(reg::view("WIDE", 0x100).map(a), 0)
            .map(reg::view("TAIL", 0x20).map(b), 0x3C);
    });
};
struct WideTailAdjacent : reg::Bundle {
    REG_BUNDLE(WideTailAdjacent);
    REG_ENTITY(a, WideRegs);
    REG_ENTITY(b, SingleReg);
    REG_LAYOUT([&] {
        return reg::address_space("WIDE_ADJACENT")
            .map(reg::view("WIDE", 0x100).map(a), 0)
            .map(reg::view("TAIL", 0x20).map(b), 0x40);
    });
};

struct ReserveRegs : reg::RegEntityBundle {
    REG_BUNDLE(ReserveRegs);
    REG(X, std::uint32_t, reg::at(0).array(reg::dims(2), reg::strides(0x100)));
    REG_SCHEMA(&ReserveRegs::X);
};
struct StaticReserveGap : reg::Bundle {
    REG_BUNDLE(StaticReserveGap);
    REG_ENTITY(e, ReserveRegs);
    REG_LAYOUT([](auto layout) {
        namespace c = ::reg::compiled;
        return c::address_space("SR")
            .map(c::view("V", 0x300).map(layout.e), 0)
            .map(c::view("RES", 4).reserve(0, 4), 0x80, 10);
    });
};
struct DynamicReserveGap : reg::Bundle {
    REG_BUNDLE(DynamicReserveGap);
    REG_ENTITY(e, ReserveRegs);
    REG_LAYOUT([&] {
        return reg::address_space("DR")
            .map(reg::view("V", 0x300).map(e), 0)
            .map(reg::view("RES", 4).reserve(0, 4), 0x80, 10);
    });
};
struct StaticReserveHit : reg::Bundle {
    REG_BUNDLE(StaticReserveHit);
    REG_ENTITY(e, ReserveRegs);
    REG_LAYOUT([](auto layout) {
        namespace c = ::reg::compiled;
        return c::address_space("SRH")
            .map(c::view("V", 0x300).map(layout.e), 0)
            .map(c::view("RES", 4).reserve(0, 4), 0x100, 10);
    });
};

void test_table_dedup() {
    reg::RegisterBank<TablesLayout> bank(reg::space(0x3000).name("TABLES"));
    auto& map = bank.map();
    // The old dedup key used only (kind, count, width, rank), so B incorrectly
    // shared A's offset table even though its final-axis stride differs.
    CHECK(!map.try_mmio_read_sized(0x2000 + 300, 4).success());
    CHECK(!map.mmio_write(0x2000 + 300, 0xBADu).success());
    for (std::uint32_t i = 0; i < 3; ++i)
        for (std::uint32_t j = 0; j < 2; ++j)
            for (std::uint32_t k = 0; k < 2; ++k) {
                const std::uint64_t addr = 0x2000 + i * 128 + j * 192 + k * 304;
                const auto value = 0x100u + 4 * i + 2 * j + k;
                CHECK(map.mmio_write(addr, value).success());
                CHECK(map.mmio_read(addr) == value);
                CHECK(bank->tables.B.at(i, j, k).ref() == value);
            }
    for (std::uint32_t i = 0; i < 3; ++i)
        for (std::uint32_t j = 0; j < 2; ++j)
            for (std::uint32_t k = 0; k < 2; ++k) {
                const std::uint64_t addr = i * 128 + j * 192 + k * 300;
                const auto value = 0x200u + 4 * i + 2 * j + k;
                CHECK(map.mmio_write(addr, value).success());
                CHECK(map.mmio_read(addr) == value);
                CHECK(bank->tables.A.at(i, j, k).ref() == value);
            }
    const auto checkpoint = bank.save();
    bank.reset();
    bank.load(checkpoint);
    CHECK(map.mmio_read(0x2000 + 304) == 0x101u);
    CHECK(map.mmio_read(300) == 0x201u);
    CHECK(!map.try_mmio_read_sized(0x2000 + 300, 4).success());
}

void test_overlap() {
    bool rejected = false;
    try {
        reg::RegisterBank<CollidingLayout> bank(reg::space(0x400).name("COLLIDE"));
    } catch (const reg::Error& e) {
        rejected = std::string(e.what()).find("conflict") != std::string::npos;
    }
    CHECK(rejected);
    bool hidden_rejected = false;
    try {
        reg::RegisterBank<HiddenConflictLayout> hidden(reg::space(0x400).name("HIDDEN_CONFLICT"));
    } catch (const reg::Error& e) {
        hidden_rejected = std::string(e.what()).find("conflict") != std::string::npos;
    }
    CHECK(hidden_rejected);
    reg::RegisterBank<DisjointLayout> bank(reg::space(0x400).name("DISJOINT"));
    CHECK(bank.map().mmio_write(0x100, 0x11).success());
    CHECK(bank.map().mmio_write(0xF0, 0x22).success());
    CHECK(bank->a.X.at(1).ref() == 0x11u);
    CHECK(bank->b.Y.ref() == 0x22u);

    bool partial_rejected = false;
    try {
        reg::RegisterBank<WideTailConflict> wide(reg::space(0x100).name("WIDE_TAIL"));
    } catch (const reg::Error& e) {
        partial_rejected = e.kind == reg::ErrorKind::Configuration;
    }
    CHECK(partial_rejected);
    reg::RegisterBank<WideTailAdjacent> adjacent(reg::space(0x100).name("WIDE_ADJACENT"));
    CHECK(adjacent.map().mmio_write(0x40, 0x123u).success());
    CHECK(adjacent->b.Y.ref() == 0x123u);
}

// Keys with identical low address bits must remain sparse without allocating
// their enormous holes. Exercise shared geometry, negative probes and full
// 64-bit addresses, including the final valid word of the default map.
struct FarSparseRegs : reg::RegEntityBundle {
    REG_BUNDLE(FarSparseRegs);
    REG(DATA, std::uint32_t, reg::at(0).array(reg::dims(128), reg::strides(1ULL << 40)));
};
struct FarSparseLayout : reg::Bundle {
    REG_BUNDLE(FarSparseLayout);
    REG_ENTITY(regs, FarSparseRegs);
    static constexpr std::uint64_t span = 128ULL << 40;
    static constexpr std::uint64_t first = 1ULL << 32;
    static constexpr std::uint64_t last = (UINT64_MAX & ~std::uint64_t{3}) - span;
    REG_LAYOUT([&] {
        const auto v = reg::view("SPARSE", span).map(regs);
        return reg::address_space("FAR_KEYS").map(v, first).map(v, last);
    });
};
struct EndSparseRegs : reg::RegEntityBundle {
    REG_BUNDLE(EndSparseRegs);
    REG(LOW, std::uint32_t, reg::at(0));
    REG(HIGH, std::uint32_t, reg::at(UINT64_MAX - 7));
};
struct EndSparseLayout : reg::Bundle {
    REG_BUNDLE(EndSparseLayout);
    REG_ENTITY(regs, EndSparseRegs);
    REG_LAYOUT([&] {
        return reg::address_space("END_KEYS")
            .map(reg::view("ENTIRE", UINT64_MAX & ~std::uint64_t{3}).map(regs), 0);
    });
};
void test_sparse_addresses() {
    reg::RegisterBank<FarSparseLayout> bank(reg::space());
    bank.finish();
    for (unsigned round = 0; round < 2; ++round)
        for (unsigned n = 0; n < 128; ++n) {
            const auto i = (n * 37) % 128;
            const auto local = std::uint64_t(i) << 40;
            const auto value = round * 128 + i + 1;
            CHECK(bank.map().mmio_write(FarSparseLayout::first + local, value).success());
            CHECK(bank.map().mmio_read(FarSparseLayout::last + local) == value);
            CHECK(bank->regs.DATA.at(i).ref() == value);
            for (const auto base : {FarSparseLayout::first, FarSparseLayout::last})
                CHECK(bank.map().try_mmio_read_sized(base + local + 4, 4).result ==
                      reg::RegMemTxResult::DecodeError);
        }
    CHECK(bank.map().describe_layout(reg::LayoutDetail::Full).find("SPARSE") != std::string::npos);

    reg::RegisterBank<EndSparseLayout> edge(reg::space());
    edge.finish();
    CHECK(edge.map().mmio_write(0, 17).success());
    CHECK(edge.map().mmio_write(UINT64_MAX - 7, 29).success());
    CHECK(edge.map().mmio_read(0) == 17 && edge.map().mmio_read(UINT64_MAX - 7) == 29);
    for (const auto hole : std::array<std::uint64_t, 3>{4, 1ULL << 60, UINT64_MAX - 11})
        CHECK(edge.map().try_mmio_read_sized(hole, 4).result == reg::RegMemTxResult::DecodeError);
    CHECK(edge.map().describe_layout(reg::LayoutDetail::Full).find("HIGH") != std::string::npos);
}

void test_reserve_warning() {
    reg::RegisterBank<StaticReserveGap> a(reg::space(0x300).name("SR"));
    reg::RegisterBank<DynamicReserveGap> b(reg::space(0x300).name("DR"));
    CHECK(a.map().layout_warnings().empty());
    CHECK(b.map().layout_warnings().empty());
    CHECK(a.map().mmio_write(0x100, 0x33).success());
    CHECK(b.map().mmio_write(0x100, 0x44).success());
    CHECK(!a.map().try_mmio_read_sized(0x80, 4).success());
    CHECK(!b.map().try_mmio_read_sized(0x80, 4).success());
    reg::RegisterBank<StaticReserveHit> hit(reg::space(0x300).name("SRH"));
    CHECK(!hit.map().layout_warnings().empty());
    CHECK(!hit.map().try_mmio_read_sized(0x100, 4).success());
}
} // namespace

int run() {
    try {
        test_prepared_indices();
        test_table_dedup();
        test_overlap();
        test_reserve_warning();
        test_sparse_addresses();
        std::cout << "formula_regressions OK\n";
        return 0;
    } catch (const std::exception& e) {
        std::cerr << "formula_regressions failed: " << e.what() << '\n';
        return 1;
    }
}
} // namespace test_formula_regressions

int main() {
    if (int rc = test_formula_diff::run())
        return rc;
    if (int rc = test_formula_fastpaths::run())
        return rc;
    if (int rc = test_formula_geometry::run())
        return rc;
    if (int rc = test_formula_regressions::run())
        return rc;
    return 0;
}
