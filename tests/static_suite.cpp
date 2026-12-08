#include <regfw/regfw.hpp>
#include <iostream>
#include <stdexcept>
#include <string_view>

#define CHECK(...)                                                                                 \
    do {                                                                                           \
        if (!(__VA_ARGS__))                                                                        \
            throw std::runtime_error(std::string("line ") + std::to_string(__LINE__) + ": " +      \
                                     #__VA_ARGS__);                                                \
    } while (false)

namespace test_static_layout {
namespace {
template <class F>
void frozen(F&& f) {
    bool caught = false;
    try {
        f();
    } catch (const reg::Error& e) {
        caught = e.kind == reg::ErrorKind::Configuration;
    }
    CHECK(caught);
}

// Explicit descriptors and schemas remain supported. The full static/dynamic
// differential is exercised through the symbolic frontend in symbolic_layout.
constexpr std::uint64_t A = 0xff71f0000000ULL, B = 0xc100000000ULL;
REG_ACCESS_FIELD(L, std::uint32_t);
REG_ACCESS_FIELD(P, std::uint32_t);
struct Shared : reg::RegEntityBundle {
    REG_BUNDLE(Shared);
    REG(SHARED, std::uint32_t, reg::at(32));
    REG_SCHEMA(&Shared::SHARED);
};
struct Macro : reg::Bundle {
    REG_BUNDLE(Macro);
    REG_ENTITY(regs, Shared);
    REG_STATIC_LAYOUT([] {
        return reg::static_address_space("MACRO").map(
            reg::static_view("REGS", 64).map(reg::target<&Macro::regs>()), 0x1000);
    });
};
struct Indexed : reg::RegEntityBundle {
    REG_BUNDLE(Indexed);
    REG(TABLE, std::uint32_t, reg::at(0).array(reg::dims(3, 4), reg::strides(16, 4)));
    REG_STATIC_INDEX(MAP, TABLE, L, P, 0);
    REG_SCHEMA(&Indexed::TABLE);
};
struct IndexedRoot : reg::Bundle {
    REG_BUNDLE(IndexedRoot);
    REG_ENTITY(regs, Indexed);
    REG_STATIC_LAYOUT([] {
        return reg::static_address_space("INDEXED").map(
            reg::static_view("REGS", 64).map(reg::target<&IndexedRoot::regs>()), A);
    });
};
std::uint64_t random(std::uint64_t& x) {
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    return x;
}
void static_index() {
    reg::RegisterBank<IndexedRoot> b(reg::space().name("INDEX")),
        generic(reg::space().name("INDEX"));
    unsigned shift = 1;
    reg::RegAccessInfo saved, other;
    unsigned bcalls = 0, gcalls = 0;
    bool invalid = false;
    generic.map().set_pre_access([](const auto&) {});
    auto setup = [&](auto& bank, reg::RegAccessInfo& info, unsigned& calls) {
        bank.map().set_access_resolver(P, [&, count = 0](const auto& i) mutable {
            calls = ++count;
            return invalid ? 9u : (i.index_as(L) + shift) % 3;
        });
        bank->regs.TABLE.on_write([&](std::uint32_t old, const reg::RegAccessInfo& i) {
            CHECK(i.stored_before == old && i.mapped_as(P) == i.index.values[0]);
            info = i;
        });
        bank->regs.TABLE.on_read([&info, count = 0](std::uint32_t value, const auto& i) mutable {
            info = i;
            return value ^ std::uint32_t(++count);
        });
        bank.finish();
    };
    setup(b, saved, bcalls);
    setup(generic, other, gcalls);
    std::uint64_t seed = 0x13579abcdefULL;
    for (unsigned k = 0; k < 2500; ++k) {
        auto x = random(seed);
        shift = (x >> 20) % 3;
        const auto logical = x % 3, col = (x >> 8) % 4;
        const unsigned width = 1u << (k % 3);
        const auto address = A + logical * 16 + col * 4;
        CHECK(b.map().mmio_write_sized(address, x, width).result ==
              generic.map().mmio_write_sized(address, x, width).result);
        auto a = b.map().try_mmio_read_sized(address, width),
             g = generic.map().try_mmio_read_sized(address, width);
        CHECK(a.result == g.result && a.value == g.value && bcalls == gcalls);
        CHECK(saved.index == other.index && saved.request_index == other.request_index &&
              saved.stored_before == other.stored_before &&
              saved.stored_after == other.stored_after &&
              saved.mapped_as(P) == other.mapped_as(P) && saved.access_group == "MAP");
        if (k % 97 == 0)
            CHECK(b.save() == generic.save());
    }
    auto copy = saved;
    auto state = b.save();
    b.reset();
    b.load(state);
    CHECK(saved.index == copy.index);
    invalid = true;
    CHECK(b.map().mmio_write(A, 1).result == reg::RegMemTxResult::AccessError);
    invalid = false;
    frozen([&] {
        b.map().clear_access_resolver(P);
    });
    frozen([&] {
        b.map().set_access_resolver(P, [](const auto&) {
            return 0u;
        });
    });
    frozen([&] {
        b.map().set_pre_access([](const auto&) {});
    });
    CHECK(b.map().mmio_write(A, 7).success());
}

struct Incomplete : reg::RegEntityBundle {
    REG_BUNDLE(Incomplete);
    REG(X, std::uint32_t, reg::at(0));
    REG(Y, std::uint32_t, reg::at(4));
    REG_SCHEMA(&Incomplete::X);
};
struct IncompleteRoot : reg::Bundle {
    REG_BUNDLE(IncompleteRoot);
    REG_ENTITY(regs, Incomplete);
    REG_STATIC_LAYOUT([] {
        return reg::static_address_space("BAD").map(
            reg::static_view("REGS", 64).map(reg::target<&IncompleteRoot::regs>()), 0);
    });
};
void schema_guard() {
    bool caught = false;
    try {
        reg::RegisterBank<IncompleteRoot> b(reg::space(64));
    } catch (const reg::Error& e) {
        caught = std::string(e.what()).find("REG_SCHEMA") != std::string::npos;
    }
    CHECK(caught);
}
struct Inner : reg::RegEntityBundle {
    REG_BUNDLE(Inner);
    REG(X, std::uint32_t, reg::at(4));
    REG_SCHEMA(&Inner::X);
};
struct Outer : reg::RegEntityBundle {
    REG_BUNDLE(Outer);
    REG_REPEAT_GROUP(inner, Inner, 2, 0x40, 0x20, 0x20);
    REG_SCHEMA(&Outer::inner);
};
struct NestedRoot : reg::Bundle {
    REG_BUNDLE(NestedRoot);
    REG_ENTITY(outer, Outer);
    REG_STATIC_LAYOUT([] {
        return reg::static_address_space("NESTED")
            .map(reg::static_view("REGS", 0x100).map(reg::target<&NestedRoot::outer>()), A)
            .map(reg::static_view("REGS", 0x100).map(reg::target<&NestedRoot::outer>()), B);
    });
};
void nested_groups() {
    reg::RegisterBank<NestedRoot> b(reg::space());
    b.finish();
    CHECK(b.map().mmio_write(A + 0x64, 55).success() && b->outer.inner[1].X.ref() == 55 &&
          b.map().mmio_read(B + 0x64) == 55);
    CHECK(b->outer.inner[1].X.address() == A + 0x64);
}
void macro_and_instances() {
    reg::RegisterBank<Macro> a(reg::space(0x2000).name("ONE")), b(reg::space(0x2000).name("TWO"));
    a.finish();
    b.finish();
    CHECK(a.map().mmio_write(0x1020, 77).success() && a->regs.SHARED.ref() == 77 &&
          b->regs.SHARED.ref() == 0);
    a.clear();
    CHECK(b.map().mmio_write(0x1020, 88).success() && b->regs.SHARED.ref() == 88);
}
} // namespace
int run() {
    try {
        static_index();
        schema_guard();
        macro_and_instances();
        nested_groups();
        std::cout << "PASS: explicit schemas and static targets, index mapping, nested "
                     "groups and independent instances\n";
                     return 0;
    } catch (const std::exception& e) {
        std::cerr << e.what() << '\n';
        return 1;
    }
}
} // namespace test_static_layout

namespace test_symbolic_layout {
namespace {
template <class F>
void frozen(F&& f) {
    bool caught = false;
    try {
        f();
    } catch (const reg::Error& e) {
        caught = e.kind == reg::ErrorKind::Configuration;
    }
    CHECK(caught);
}

constexpr std::uint64_t A = 0xff71f0000000ULL, B = 0xc100000000ULL, C = 0xc200000000ULL;
REG_ACCESS_FIELD(Route, std::uint32_t);
REG_ACCESS_FIELD(L, std::uint32_t);
REG_ACCESS_FIELD(P, std::uint32_t);
REG_PRE_ACCESS(Check);
struct Private : reg::RegEntityBundle {
    REG_BUNDLE(Private);
    REG(TABLE, std::uint32_t, reg::at(0).array(reg::dims(2, 4), reg::strides(16, 4)));
    REG(RC, std::uint32_t, reg::at(64).access(reg::rc));
    REG(MASK, std::uint32_t, reg::at(68).mask(0x00ff00ff));
    REG(WIDE, reg::u512, reg::at(128));
    REG_ACCESS_GROUP(MAP,
                     .members = {TABLE},
                     .coordinates = {{L, 1}},
                     .derive = {reg::map_index(L, P).using_resolver(P)});
};
struct Shared : reg::RegEntityBundle {
    REG_BUNDLE(Shared);
    REG(SHARED, std::uint32_t, reg::at(32));
};
struct Patch : reg::RegEntityBundle {
    REG_BUNDLE(Patch);
    REG(PATCH, std::uint32_t, reg::at(0));
};
template <bool Static>
struct Layout : reg::Bundle {
    REG_BUNDLE(Layout);
    REG_REPEAT_ENTITY(vf, Private, 4, reg::entity().reset_per_instance(reg::ResetScope::Vf));
    REG_ENTITY(shared, Shared, reg::entity().reset_scope({reg::ResetScope::Pf}));
    REG_ENTITY(patch, Patch);
    void configure_layout(reg::RegisterMap& map) {
        if constexpr (Static) {
            reg::detail::apply_declared_layout(
                map, this, reg::detail::DeclaredLayoutSpec<Layout>{[](auto layout) {
                    auto v = layout.view("DEVICE", 0x400)
                                 .map_repeat("VF", 0, reg::repeat(4).stride(0x100), [&](auto i) {
                                     return layout.view("REGS", 0x100)
                                         .identity(1)
                                         .using_resolver(Route)
                                         .using_pre_access(Check)
                                         .map(layout.vf[i])
                                         .map(layout.shared);
                                 });
                    return layout.address_space("ROOT")
                        .map(v, A)
                        .map(v, B)
                        .map(v.read_only_ignore_writes(), C)
                        .map(layout.view("PATCH", 0x100).map(layout.patch), A + 0x400, 2)
                        .map(layout.view("RESERVED", 0x100).reserve(0, 4), B + 0x100, 3);
                }});
        } else {
            auto v = reg::view("DEVICE", 0x400)
                         .map_repeat("VF", 0, reg::repeat(4).stride(0x100), [&](auto i) {
                             return reg::view("REGS", 0x100)
                                 .identity(1)
                                 .using_resolver(Route)
                                 .using_pre_access(Check)
                                 .map(vf[i])
                                 .map(shared);
                         });
            reg::apply_layout(map,
                              reg::address_space("ROOT")
                                  .map(v, A)
                                  .map(v, B)
                                  .map(v.read_only_ignore_writes(), C)
                                  .map(reg::view("PATCH", 0x100).map(patch), A + 0x400, 2)
                                  .map(reg::view("RESERVED", 0x100).reserve(0, 4), B + 0x100, 3));
        }
    }
};
std::uint64_t random(std::uint64_t& x) {
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    return x;
}
void differential() {
    reg::RegisterBank<Layout<true>> fast(reg::space().name("TEST"));
    reg::RegisterBank<Layout<false>> dynamic(reg::space().name("TEST"));
    unsigned shift = 1;
    std::uint64_t a_effect = 0, b_effect = 0;
    reg::RegAccessInfo a_info, b_info;
    auto setup = [&](auto& bank, std::uint64_t& effect, reg::RegAccessInfo& saved) {
        bank.map().set_identity_resolver(Route, [&](const auto& r) {
            return (r.request_id + shift) % 4;
        });
        bank.map().set_access_resolver(P, [&](const auto& i) {
            return (i.index_as(L) + shift + i.resolved_id()) % 4;
        });
        bank.map().set_pre_access(Check, [&](const auto& i) {
            effect += i.index.linear() + i.resolved_id();
        });
        for (unsigned v = 0; v < 4; ++v) {
            bank->vf[v].TABLE.on_write([&](std::uint32_t old, const reg::RegAccessInfo& i) {
                effect += old + i.stored_after + i.mapped_as(P);
                saved = i;
            });
            bank->vf[v].TABLE.on_read([&](std::uint32_t value, const auto& i) {
                effect += value + i.request_id();
                saved = i;
                return value ^ 0xa5a5u;
            });
            bank->vf[v].TABLE.on_read_complete([&](std::uint32_t value, const auto& i) {
                effect += value + i.index.linear();
            });
        }
        bank.finish();
    };
    dynamic.map().set_pre_access([](const auto&) {});
    setup(fast, a_effect, a_info);
    setup(dynamic, b_effect, b_info);
    CHECK(fast.map().layout_warnings().size() == dynamic.map().layout_warnings().size());
    std::uint64_t seed = 0x123456789abcdefULL;
    const unsigned offsets[] = {0, 4, 8, 12, 16, 28, 32, 48, 64, 68, 128, 132, 156, 188, 252};
    for (unsigned k = 0; k < 6000; ++k) {
        auto x = random(seed);
        shift = (x >> 32) % 4;
        auto address = (x % 3 == 0   ? A
                        : x % 3 == 1 ? B
                                     : C) +
                       ((x >> 4) % 4) * 0x100 + offsets[(x >> 8) % 15];
        unsigned width = 1u << ((x >> 16) % 4);
        address += ((x >> 24) % 4) & ~(width - 1);
        auto w1 = fast.map().mmio_write_sized(address, x, width),
             w2 = dynamic.map().mmio_write_sized(address, x, width);
        CHECK(w1.result == w2.result);
        auto r1 = fast.map().try_mmio_read_sized(address, width),
             r2 = dynamic.map().try_mmio_read_sized(address, width);
        CHECK(r1.result == r2.result && r1.value == r2.value && a_effect == b_effect);
        CHECK(a_info.address == b_info.address &&
              a_info.resolved_address == b_info.resolved_address && a_info.index == b_info.index &&
              a_info.request_index == b_info.request_index && a_info.view_path == b_info.view_path);
        if (k % 113 == 0) {
            CHECK(fast.save() == dynamic.save());
            auto saved = fast.save();
            fast.load(saved);
            dynamic.load(saved);
        }
    }
    CHECK(fast->vf[0].metadata().size() == 4);
    CHECK(fast.save() == dynamic.save());
    // Read and write halves of wide transactions survive snapshots, with shared aliases.
    shift = 0;
    for (unsigned k = 0; k < 8; ++k) {
        CHECK(fast.map().mmio_write(A + 0x200 + 128 + k * 4, k + 17).success());
    }
    auto snapshot = fast.save();
    fast.load(snapshot);
    for (unsigned k = 8; k < 16; ++k)
        CHECK(fast.map().mmio_write(B + 0x200 + 128 + k * 4, k + 17).success());
    CHECK(fast->vf[2].WIDE.ref().word(0) == (std::uint64_t(18) << 32 | 17));
    CHECK(fast.map().mmio_write(B + 32, 99).success() && fast->shared.SHARED.ref() == 99 &&
          fast.map().mmio_read(C + 0x300 + 32) == 99);
    CHECK(fast.map().mmio_write(C + 32, 7).result == reg::RegMemTxResult::Ignored &&
          fast->shared.SHARED.ref() == 99);
    frozen([&] {
        fast.map().clear_identity_resolver(Route);
    });
    frozen([&] {
        fast.map().clear_access_resolver(P);
    });
    frozen([&] {
        fast.map().clear_pre_access(Check);
    });
    CHECK(fast.map().mmio_write(B + 0x200 + 4, 1).success());
    CHECK(fast.map().describe_layout(reg::LayoutDetail::Full).find("VF") != std::string::npos);
    CHECK(fast.map().explain_address(B + 32).find("SHARED") != std::string::npos);
}
struct Macro : reg::Bundle {
    REG_BUNDLE(Macro);
    REG_ENTITY(regs, Shared);
    REG_LAYOUT([](auto layout) {
        namespace reg = ::reg::compiled;
        return reg::address_space("MACRO").map(reg::view("REGS", 64).map(layout.regs), 0x1000);
    });
};
struct Indexed : reg::RegEntityBundle {
    REG_BUNDLE(Indexed);
    REG(TABLE, std::uint32_t, reg::at(0).array(reg::dims(3, 4), reg::strides(16, 4)));
    REG_STATIC_INDEX(MAP, TABLE, L, P, 0);
};
struct IndexedRoot : reg::Bundle {
    REG_BUNDLE(IndexedRoot);
    REG_ENTITY(regs, Indexed);
    REG_LAYOUT([](auto layout) {
        namespace reg = ::reg::compiled;
        return reg::static_address_space("INDEXED").map(
            reg::static_view("REGS", 64).map(layout.regs), A);
    });
};
void static_index() {
    reg::RegisterBank<IndexedRoot> b(reg::space().name("INDEX")),
        generic(reg::space().name("INDEX"));
    unsigned shift = 1;
    reg::RegAccessInfo saved, other;
    unsigned bcalls = 0, gcalls = 0;
    bool invalid = false;
    generic.map().set_pre_access([](const auto&) {});
    auto setup = [&](auto& bank, reg::RegAccessInfo& info, unsigned& calls) {
        bank.map().set_access_resolver(P, [&, count = 0](const auto& i) mutable {
            calls = ++count;
            return invalid ? 9u : (i.index_as(L) + shift) % 3;
        });
        bank->regs.TABLE.on_write([&](std::uint32_t old, const reg::RegAccessInfo& i) {
            CHECK(i.stored_before == old && i.mapped_as(P) == i.index.values[0]);
            info = i;
        });
        bank->regs.TABLE.on_read([&info, count = 0](std::uint32_t value, const auto& i) mutable {
            info = i;
            return value ^ std::uint32_t(++count);
        });
        bank.finish();
    };
    setup(b, saved, bcalls);
    setup(generic, other, gcalls);
    std::uint64_t seed = 0x13579abcdefULL;
    for (unsigned k = 0; k < 2500; ++k) {
        auto x = random(seed);
        shift = (x >> 20) % 3;
        const auto logical = x % 3, col = (x >> 8) % 4;
        const unsigned width = 1u << (k % 3);
        const auto address = A + logical * 16 + col * 4;
        CHECK(b.map().mmio_write_sized(address, x, width).result ==
              generic.map().mmio_write_sized(address, x, width).result);
        auto a = b.map().try_mmio_read_sized(address, width),
             g = generic.map().try_mmio_read_sized(address, width);
        CHECK(a.result == g.result && a.value == g.value && bcalls == gcalls);
        CHECK(saved.index == other.index && saved.request_index == other.request_index &&
              saved.stored_before == other.stored_before &&
              saved.stored_after == other.stored_after &&
              saved.mapped_as(P) == other.mapped_as(P) && saved.access_group == "MAP");
        if (k % 97 == 0)
            CHECK(b.save() == generic.save());
    }
    auto copy = saved;
    auto state = b.save();
    b.reset();
    b.load(state);
    CHECK(saved.index == copy.index);
    invalid = true;
    CHECK(b.map().mmio_write(A, 1).result == reg::RegMemTxResult::AccessError);
    invalid = false;
    frozen([&] {
        b.map().clear_access_resolver(P);
    });
    frozen([&] {
        b.map().set_access_resolver(P, [](const auto&) {
            return 0u;
        });
    });
    frozen([&] {
        b.map().set_pre_access([](const auto&) {});
    });
    CHECK(b.map().mmio_write(A, 7).success());
}

struct Incomplete : reg::RegEntityBundle {
    REG_BUNDLE(Incomplete);
    REG(X, std::uint32_t, reg::at(0));
    REG(Y, std::uint32_t, reg::at(4));
    REG_SCHEMA(&Incomplete::X);
};
struct IncompleteRoot : reg::Bundle {
    REG_BUNDLE(IncompleteRoot);
    REG_ENTITY(regs, Incomplete);
    REG_LAYOUT([](auto layout) {
        namespace reg = ::reg::compiled;
        return reg::static_address_space("BAD").map(reg::static_view("REGS", 64).map(layout.regs),
                                                    0);
    });
};
void schema_guard() {
    bool caught = false;
    try {
        reg::RegisterBank<IncompleteRoot> b(reg::space(64));
    } catch (const reg::Error& e) {
        caught = std::string(e.what()).find("REG_SCHEMA") != std::string::npos;
    }
    CHECK(caught);
}
struct ManualEntity : reg::RegEntityBundle {
    explicit ManualEntity(reg::RegScope scope) : RegEntityBundle(std::move(scope)) {
    }
    REG(VALUE, std::uint32_t, reg::at(0));
};
struct ManualRoot : reg::Bundle {
    explicit ManualRoot(reg::RegScope scope) : Bundle(std::move(scope)) {
    }
    REG_ENTITY(regs, ManualEntity);
    REG_LAYOUT([&] {
        return reg::address_space("MANUAL").map(reg::view("REGS", 64).map(regs), 0);
    });
};
void manual_constructors() {
    reg::RegisterBank<ManualRoot> b(reg::space(64));
    b.finish();
    CHECK(b.map().mmio_write(0, 123).success() && b->regs.VALUE.ref() == 123);
}
struct Inner : reg::RegEntityBundle {
    REG_BUNDLE(Inner);
    REG(X, std::uint32_t, reg::at(4));
};
struct Outer : reg::RegEntityBundle {
    REG_BUNDLE(Outer);
    REG_REPEAT_GROUP(inner, Inner, 2, 0x40, 0x20, 0x20);
};
struct NestedRoot : reg::Bundle {
    REG_BUNDLE(NestedRoot);
    REG_ENTITY(outer, Outer);
    REG_LAYOUT([](auto layout) {
        namespace reg = ::reg::compiled;
        return reg::static_address_space("NESTED")
            .map(reg::static_view("REGS", 0x100).map(layout.outer), A)
            .map(reg::static_view("REGS", 0x100).map(layout.outer), B);
    });
};
void nested_groups() {
    reg::RegisterBank<NestedRoot> b(reg::space());
    b.finish();
    CHECK(b.map().mmio_write(A + 0x64, 55).success() && b->outer.inner[1].X.ref() == 55 &&
          b.map().mmio_read(B + 0x64) == 55);
    CHECK(b->outer.inner[1].X.address() == A + 0x64);
}
struct DenseEntity : reg::RegEntityBundle {
    REG_BUNDLE(DenseEntity);
    REG(TABLE, std::uint32_t, reg::at(0).array(reg::dims(512), reg::strides(8)));
};
struct DenseRoot : reg::Bundle {
    REG_BUNDLE(DenseRoot);
    REG_ENTITY(regs, DenseEntity);
    void configure_layout(reg::RegisterMap& map) {
        static const auto plan = reg::detail::build_formula_layout_runtime<DenseRoot, [] {
            auto v = reg::static_view("DENSE", 4096).map(reg::target<&DenseRoot::regs>());
            return reg::static_address_space("DENSE").map(v, A).map(v, B);
        }>();
        CHECK(plan.mounts.size() == 2 && plan.arrays.size() == 1);
        reg::detail::install_formula_layout(map, this, plan.view());
    }
};
void strided_array_holes() {
    reg::RegisterBank<DenseRoot> b(reg::space());
    b.finish();
    CHECK(b.map().mmio_write(A + 16, 22).success() && b->regs.TABLE.at(2).ref() == 22 &&
          b.map().mmio_read(B + 16) == 22);
    CHECK(b.map().try_mmio_read_sized(A + 4, 4).result == reg::RegMemTxResult::DecodeError);
    CHECK(b.map().try_mmio_read_sized(B + 4092, 4).result == reg::RegMemTxResult::DecodeError);
    CHECK(b.map().try_mmio_read_sized(A + 4096, 4).result == reg::RegMemTxResult::DecodeError);
}
struct SelectedNested : reg::Bundle {
    REG_BUNDLE(SelectedNested);
    REG_REPEAT_ENTITY(outer, Outer, 2);
    REG_LAYOUT([](auto layout) {
        return layout.address_space("SELECTED")
            .map(layout.view("INNER", 32).map(layout.outer[1].inner[1]), A);
    });
};
void selected_nested() {
    reg::RegisterBank<SelectedNested> b(reg::space());
    b.finish();
    CHECK(b.map().mmio_write(A + 4, 91).success());
    CHECK(b->outer[1].inner[1].X.ref() == 91 && b->outer[0].inner[1].X.ref() == 0);
}
static_assert(reg::detail::automatic_member_count<Private>() == 0);
static_assert(reg::detail::automatic_member_count<Layout<true>>() == 3);

struct NamedConstructors : reg::Bundle {
    explicit NamedConstructors(reg::RegScope s) : Bundle(std::move(s)) {
    }
    REG_ENTITY(view, ManualEntity);
    REG_ENTITY(address_space, ManualEntity);
    REG_LAYOUT([](auto layout) {
        namespace reg = ::reg::compiled;
        return reg::address_space("NAMES")
            .map(reg::view("V", 4).map(layout.view), 0)
            .map(reg::view("S", 4).map(layout.address_space), 4);
    });
};
void named_constructors() {
    reg::RegisterBank<NamedConstructors> b(reg::space(8));
    b.finish();
    b.map().mmio_write(0, 11);
    b.map().mmio_write(4, 22);
    CHECK(b->view.VALUE.ref() == 11 && b->address_space.VALUE.ref() == 22);
}

void macro_and_instances() {
    reg::RegisterBank<Macro> a(reg::space(0x2000).name("ONE")), b(reg::space(0x2000).name("TWO"));
    a.finish();
    b.finish();
    CHECK(a.map().mmio_write(0x1020, 77).success() && a->regs.SHARED.ref() == 77 &&
          b->regs.SHARED.ref() == 0);
    a.clear();
    CHECK(b.map().mmio_write(0x1020, 88).success() && b->regs.SHARED.ref() == 88);
}
} // namespace
int run() {
    try {
        differential();
        static_index();
        schema_guard();
        macro_and_instances();
        manual_constructors();
        nested_groups();
        strided_array_holes();
        selected_nested();
        named_constructors();
        std::cout << "PASS: automatic schema / symbolic / dynamic "
                     "differential, live hooks, overlays, aliases, wide snapshot, independent "
                     "instances\n";
                     return 0;
    } catch (const std::exception& e) {
        std::cerr << e.what() << '\n';
        return 1;
    }
}
} // namespace test_symbolic_layout

namespace test_static_runtime_errors {
// The native single-pass layout builder reports geometry violations when a
// layout is installed rather than instantiating a large consteval plan.

struct R : reg::RegEntityBundle {
    REG_BUNDLE(R);
    REG(X, std::uint32_t, reg::at(0));
    REG_SCHEMA(&R::X);
};
struct Range : reg::Bundle {
    REG_BUNDLE(Range);
    REG_ENTITY(r, R);
    REG_LAYOUT([](auto l) {
        return l.address_space("S").map(l.view("V", 64).map(l.r), 0xfffffffffffffffcULL);
    });
};
struct Nested : reg::Bundle {
    REG_BUNDLE(Nested);
    REG_ENTITY(r, R);
    REG_LAYOUT([](auto l) {
        return l.address_space("S").map(
            l.view("A", 64).identity(1).map(l.view("B", 64).identity(2).map(l.r)), 0x1000);
    });
};
struct OutOfRangeIndex : reg::Bundle {
    REG_BUNDLE(OutOfRangeIndex);
    REG_REPEAT_ENTITY(r, R, 4);
    REG_LAYOUT([](auto l) {
        return l.address_space("S").map(l.view("V", 64).map(l.r[4]), 0);
    });
};
struct DynamicReg : reg::RegEntityBundle {
    REG_BUNDLE(DynamicReg);
    REG_DYNAMIC(X, std::uint32_t, reg::at(0));
};
struct DynamicInStatic : reg::Bundle {
    REG_BUNDLE(DynamicInStatic);
    REG_ENTITY(r, DynamicReg);
    REG_LAYOUT([](auto l) {
        return l.address_space("S").map(l.view("V", 64).map(l.r), 0);
    });
};
template <class B>
void expects_error(std::string_view expected) {
    try {
        reg::RegisterBank<B> bank(reg::space());
    } catch (const reg::Error& e) {
        if (std::string_view(e.what()).find(expected) != std::string_view::npos)
            return;
        throw;
    } catch (std::string_view e) {
        if (e.find(expected) != std::string_view::npos)
            return;
        throw;
    } catch (const char* e) {
        if (std::string_view(e).find(expected) != std::string_view::npos)
            return;
        throw;
    }
    throw std::runtime_error("native layout failed to reject an invalid declaration");
}
int run() {
    try {
        expects_error<Range>("static view outside parent/unaligned");
        expects_error<Nested>("nested static identity domains unsupported");
        expects_error<OutOfRangeIndex>("symbolic entity index out of range");
        expects_error<DynamicInStatic>("REG_DYNAMIC requires dynamic REG_LAYOUT");
        std::cout << "native layout validation: 4/4 rejected\n";
        return 0;
    } catch (const std::exception& e) {
        std::cerr << e.what() << "\n";
        return 1;
    } catch (const char* e) {
        std::cerr << e << "\n";
        return 1;
        return 0;
    } catch (std::string_view e) {
        std::cerr << e << "\n";
        return 1;
    }
}
} // namespace test_static_runtime_errors

int main() {
    if (int rc = test_static_layout::run())
        return rc;
    if (int rc = test_symbolic_layout::run())
        return rc;
    if (int rc = test_static_runtime_errors::run())
        return rc;
    return 0;
}
