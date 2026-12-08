#include <regfw/regfw.hpp>
#include <iostream>
#include <stdexcept>
#include <type_traits>
#include <vector>
#include <string>
#include <random>

#define CHECK(...)                                                                                 \
    do {                                                                                           \
        if (!(__VA_ARGS__))                                                                        \
            throw std::runtime_error(std::string("line ") + std::to_string(__LINE__) + ": " +      \
                                     #__VA_ARGS__);                                                \
    } while (false)

namespace test_entity_view {
namespace {
struct Shared : reg::RegEntityBundle {
    REG_BUNDLE(Shared);
    REG(VALUE, std::uint32_t, reg::at(0).reset(7));
};
struct Business : reg::RegEntityBundle {
    REG_BUNDLE(Business);
    REG(VALUE, std::uint32_t, reg::at(0));
    REG(ITEMS, std::uint32_t, reg::at(0x10).array(reg::dims(6), reg::strides(8)));
};
union NativeCounter {
    std::uint32_t u32;
    struct {
        std::uint32_t count : 24;
        std::uint32_t flags : 8;
    } bits;
};
struct NativeArrays : reg::RegEntityBundle {
    REG_BUNDLE(NativeArrays);
    REG(ITEMS, NativeCounter, reg::at(0).array(reg::dims(6), reg::strides(8)));
    REG(GRID, NativeCounter, reg::at(0x40).array(reg::dims(2, 3), reg::strides(32, 8)));
};
struct Doorbell : reg::RegEntityBundle {
    REG_BUNDLE(Doorbell);
    REG(VALUE, std::uint32_t, reg::at(0));
};
struct Layout : reg::Bundle {
    REG_BUNDLE(Layout);
    REG_ENTITY(shared, Shared);
    REG_REPEAT_ENTITY(vf, Business, 2, reg::entity().reset_per_instance(reg::ResetScope::Vf));
    REG_REPEAT_ENTITY(doorbells, Doorbell, 2);
    REG_LAYOUT([&] {
        return reg::address_space("IO")
            .map(reg::view("SHARED", 4).map(shared), 0)
            .map_repeat(
                "DIRECT_VF",
                0x1000,
                reg::repeat(2).stride(0x100),
                [&](auto i) {
                    return reg::view("VF", 0x100).map(vf[i]).map(shared.VALUE, 0x40).identity(1);
                })
            .map_repeat("WINDOWS",
                        0x2000,
                        reg::repeat(2).stride(0x200),
                        [&](auto i) {
                            return reg::view("WINDOW", 0x200)
                                .map(vf[i])
                                .map(shared.VALUE, 0x40)
                                .map(doorbells[i].VALUE, 0x100)
                                .identity(1);
                        })
            .map(reg::view("RO", 4).map(shared).read_only_ignore_writes(), 0x3000);
    });
};
template <class F>
void fails(F&& action, reg::ErrorKind kind) {
    bool caught = false;
    try {
        action();
    } catch (const reg::Error& error) {
        caught = true;
        CHECK(error.kind == kind);
    }
    CHECK(caught);
}
void automatic_ownership_and_mapping() {
    static_assert(!std::is_copy_constructible_v<reg::RegEntity>);
    static_assert(std::same_as<reg::TypedReg<std::uint32_t, 1, false>,
                               reg::RegView<std::uint32_t, 1, false>>);
    reg::RegisterBank<Layout> bank(reg::space(0x4000).name("ENTITY_VIEW"));
    auto& map = bank.map();
    CHECK(map.entity_count() == 7 && map.total_node_data_count() == 17);
    CHECK(map.mapped_view_count() == 7);
    auto initial = map.dump_state_versioned();
    CHECK(initial.schema.slots.size() == 7 && initial.data.size() == 17);
    unsigned writes = 0;
    bank->shared.VALUE.on_write([&] {
        ++writes;
    });
    bool redirect = false;
    unsigned commands = 0;
    for (unsigned i = 0; i < 2; ++i)
        bank->doorbells[i].VALUE.on_write([&, i](const reg::RegAccessInfo& info) {
            CHECK(info.request_id() == 0 && info.resolved_id() == i);
            ++commands;
        });
    map.set_identity_resolver([&](const auto& request) {
        return redirect && request.request_id == 0 ? 1u : request.request_id;
    });
    bank.finish();
    for (unsigned i = 0; i < 2; ++i) {
        CHECK(map.mmio_write(0x2000 + i * 0x200, 10 + i).success());
        CHECK(bank->vf[i].VALUE.ref() == 10 + i);
        CHECK(map.mmio_read(0x1000 + i * 0x100) == 10 + i);
        CHECK(map.mmio_write(0x2040 + i * 0x200, 20 + i).success());
        CHECK(map.mmio_read(0x1040) == 20 + i && map.mmio_read(0x1140) == 20 + i);
    }
    CHECK(writes == 2 && bank->shared.VALUE.ref() == 21);
    CHECK(map.mmio_write(0x3000, 99).result == reg::RegMemTxResult::Ignored);
    CHECK(map.mmio_read(0x3000) == 21 && writes == 2);
    CHECK(map.try_mmio_read_sized(0x2014, 4).result == reg::RegMemTxResult::DecodeError);
    redirect = true;
    CHECK(map.mmio_write(0x2000, 55).success() && bank->vf[1].VALUE.ref() == 55 &&
          bank->vf[0].VALUE.ref() == 10);
    CHECK(map.mmio_write(0x2100, 1).success() && commands == 1);
    CHECK(map.mmio_read(0x1000) == 55);
    map.reset_matching({reg::ResetRequest::VfFlr, 1});
    CHECK(bank->vf[1].VALUE.ref() == 0 && bank->vf[0].VALUE.ref() == 10 &&
          bank->shared.VALUE.ref() == 21);
    map.restore_state_versioned(initial);
    CHECK(bank->shared.VALUE.ref() == 7 && map.entity_count() == 7 && map.mapped_view_count() == 7);
}
void span_bounds_and_lifetime() {
    reg::RegisterBank<Layout> bank(reg::space(0x4000).name("SPANS").finalize());
    auto root = bank->vf[0].ITEMS;
    auto middle = root.subspan(2, 3);
    CHECK(middle.size() == 3 && middle.size_bytes() == 12);
    CHECK(&middle.entity() == &root.entity());
    CHECK(root.entity().element_count() == 6 && root.entity().storage_bytes() == 24 &&
          root.entity().width_bits() == 32);
    CHECK(middle.address() == 0x1020 && middle.address_span_bytes() == 20);
    CHECK(middle.data() == &root.at(2).ref());
    middle.at(0).ref() = 31;
    middle.at_element(2).ref() = 49;
    CHECK(root.at(2).ref() == 31 && root.at(4).ref() == 49);
    CHECK(root.at(2).size() == 1);
    CHECK(bank.map().mmio_read(0x2020) == 31);
    fails(
        [&] {
            (void)middle.at(3);
        },
        reg::ErrorKind::Access);
    fails(
        [&] {
            (void)middle.subspan(4);
        },
        reg::ErrorKind::Access);
    fails(
        [&] {
            (void)middle.subspan(1, 3);
        },
        reg::ErrorKind::Access);
    auto empty = root.subspan(root.size());
    CHECK(empty.empty() && empty.data() == nullptr && empty.address_span_bytes() == 0);
    CHECK(&empty.entity() == &root.entity());
    fails(
        [&] {
            (void)empty.address();
        },
        reg::ErrorKind::Access);
    fails(
        [&] {
            (void)empty.at(0);
        },
        reg::ErrorKind::Access);
    reg::RegView<std::uint32_t, 1, false> unbound;
    CHECK(unbound.empty() && unbound.data() == nullptr);
    CHECK(unbound.subspan(0).empty());
    auto copy = middle;
    const auto views = bank.map().mapped_view_count();
    auto moved = std::move(bank);
    copy.at(1).ref() = 42;
    CHECK(moved->vf[0].ITEMS.at(3).ref() == 42 && moved.map().mapped_view_count() == views);
    CHECK(moved.map().entity_count() == 7);
    CHECK(copy.is_alive() && copy.at(1).ref() == 42);
    // Views borrow storage; callers stop using them before clearing the bank.
}
void native_element_views() {
    using Element = reg::RegView<NativeCounter>;
    std::optional<Element> saved;
    {
        reg::RegisterBank<NativeArrays> bank(reg::space(0x100).name("NATIVE"));
        auto& items = bank->ITEMS;
        auto slice = items.subspan(1, 4).subspan(1, 2);
        saved.emplace(slice.at(1));
        saved->bits.count = 31;
        CHECK(items.at(3).ref().u32 == 31);
        auto copied = *saved;
        auto moved = std::move(copied);
        CHECK(copied.is_alive() && copied.bits.count == 31);
        moved.bits.flags = 7;
        CHECK(items.at_element(3).u32 == (7u << 24 | 31));
        moved = items.at(0);
        moved.u32 = 17;
        CHECK(items.data()[0].u32 == 17 && saved->bits.count == 31);
        auto grid_element = bank->GRID.at(1, 2);
        grid_element.bits.count = 42;
        CHECK(bank->GRID.at_element(5).ref().u32 == 42);
        CHECK(bank.map().mmio_read(0x40 + 32 + 16) == 42);
        fails(
            [&] {
                (void)bank->GRID.at(2, 0);
            },
            reg::ErrorKind::Access);
        fails(
            [&] {
                (void)bank->GRID.at(0, 3);
            },
            reg::ErrorKind::Access);
        fails(
            [&] {
                (void)items.at(-1);
            },
            reg::ErrorKind::Access);
        auto empty = slice.subspan(2).subspan(0);
        CHECK(empty.data() == nullptr && empty.size() == 0);
        auto other_bank = std::move(bank);
        CHECK(saved->is_alive());
    }
    // Destruction of a borrowed view does not touch the bank.
    saved.reset();
}
struct BadView : reg::RegViewBundle {
    REG_BUNDLE(BadView);
    REG(ACCIDENTAL_STORAGE, std::uint32_t, reg::at(0));
};
struct NestedBadView : reg::RegViewBundle {
    REG_BUNDLE(NestedBadView);
    REG_GROUP(child, Business, 0, 0x100);
};
void invalid_views() {
    fails(
        [] {
            reg::RegisterBank<BadView> bad(reg::space(0x100).name("BAD"));
        },
        reg::ErrorKind::Configuration);
    fails(
        [] {
            reg::RegisterBank<NestedBadView> bad(reg::space(0x100).name("NESTED_BAD"));
        },
        reg::ErrorKind::Configuration);
    reg::RegisterBank<Shared> first(reg::space(0x100).name("FIRST"));
    reg::RegisterBank<Shared> second(reg::space(0x100).name("SECOND"));
    fails(
        [&] {
            reg::apply_layout(
                first.map(),
                reg::address_space("CROSS_MAP").map(reg::view("BAD", 4).map(second->VALUE), 0x40));
        },
        reg::ErrorKind::Configuration);
    auto stale = reg::address_space("STALE").map(reg::view("BAD", 4).map(second->VALUE), 0x40);
    second.clear();
    fails(
        [&] {
            reg::apply_layout(first.map(), stale);
        },
        reg::ErrorKind::Configuration);
}
} // namespace
int run() try {
    automatic_ownership_and_mapping();
    span_bounds_and_lifetime();
    native_element_views();
    invalid_views();
    std::cout << "PASS: automatic RegEntity/RegView ownership, repeat/shared routing, permissions, "
                 "commands, snapshots, reset, bounded slices and lifetime checks\n";
                 return 0;
} catch (const std::exception& error) {
    std::cerr << error.what() << '\n';
    return 1;
}
} // namespace test_entity_view

namespace test_view_validation {
struct Leaf : reg::RegEntityBundle {
    REG_BUNDLE(Leaf);
    REG(VALUE, std::uint32_t, reg::at(0));
};
struct Storage : reg::Bundle {
    REG_BUNDLE(Storage);
    REG_ENTITY(one, Leaf);
    REG_REPEAT_ENTITY(many, Leaf, 4);
};
template <class F>
void fails(F f) {
    bool error = false;
    try {
        f();
    } catch (const reg::Error& e) {
        error = e.kind == reg::ErrorKind::Configuration;
    }
    CHECK(error);
}
int run() try {
    reg::RegisterBank<Storage> bank(reg::space(0x4000));
    auto& map = bank.map();
    auto invalid = [&](const reg::AddressSpace& space) {
        fails([&] {
            reg::apply_layout(map, space);
        });
    };
    invalid(
        reg::address_space("ROOT").map(reg::view("SMALL", 4).map(reg::view("OUTSIDE", 4), 4), 0));
    invalid(reg::address_space("ROOT").map(reg::view("OFFSET", 4).map(bank->one), 1));
    invalid(reg::address_space("ROOT").map(reg::view("ZERO", 0), 0));
    invalid(reg::address_space("ROOT").map(
        reg::view("BAD_ID", 4)
            .map(bank->one)
            .using_resolver(reg::FieldKey<struct Tag, std::uint32_t>{"R"}),
        0));
    auto repeat = [&](reg::RepeatSpec spec) {
        return reg::address_space("R").map_repeat("V", 0, spec, [&](auto i) {
            return reg::view("I", 8).map(bank->many[i]);
        });
    };
    fails([&] {
        (void)repeat(reg::repeat(0).stride(4));
    });
    fails([&] {
        (void)repeat(reg::repeat(UINT64_MAX).stride(4));
    });
    fails([&] {
        (void)repeat(reg::repeat(2).stride(3));
    });
    invalid(reg::address_space("ROOT").map_repeat(
        "DIFFERENT", 0, reg::repeat(2).stride(0x100), [&](auto i) {
            return reg::view(i ? "B" : "A", 4).map(bank->many[i]);
        }));
    auto local = [&](reg::RepeatSpec spec) {
        return reg::view("PARENT", 0x400).map_repeat("VF", 0x100, spec, [&](auto i) {
            return reg::view("I", 8).map(bank->many[i]);
        });
    };
    fails([&] {
        (void)local(reg::repeat(0).stride(4));
    });
    fails([&] {
        (void)local(reg::repeat(UINT64_MAX).stride(4));
    });
    fails([&] {
        (void)local(reg::repeat(2).stride(3));
    });
    fails([&] {
        (void)local(reg::repeat(4).stride(0x100));
    });
    invalid(reg::address_space("ROOT").map(
        reg::view("PARENT", 0x400)
            .map_repeat("DIFFERENT",
                        0,
                        reg::repeat(2).stride(0x100),
                        [&](auto i) {
                            return reg::view(i ? "B" : "A", 4).map(bank->many[i]);
                        }),
        0));
    reg::RegisterBank<Storage> other(reg::space(0x4000));
    invalid(reg::address_space("ROOT").map(reg::view("FOREIGN", 0x100).map(other->one), 0));
    auto stale = reg::view("STALE", 0x100).map(other->one);
    other.clear();
    invalid(reg::address_space("ROOT").map(stale, 0));
    reg::apply_layout(map,
                      reg::address_space("ROOT").map_repeat(
                          "VF", 0x1000, reg::repeat(4).stride(0x100), [&](auto i) {
                              return reg::view("I", 0x100).map(bank->many[i]);
                          }));
    bank.finish();
    CHECK(map.mmio_write(0x1200, 99).success());
    CHECK(bank->many[2].VALUE.ref() == 99);
    fails([&] {
        reg::apply_layout(map, reg::address_space("LATE").map(reg::view("V", 4).map(bank->one), 0));
    });
    std::cout << "PASS: view boundaries, alignment, repeat shape/count/stride, live same-bank "
                 "ownership, stale handles and frozen layout\n";
                 return 0;
} catch (const std::exception& e) {
    std::cerr << e.what() << '\n';
    return 1;
}
} // namespace test_view_validation

namespace test_view_pre_access {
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

constexpr std::uint64_t A = 0xff71f0000000ULL, B = 0xc100000000ULL;
REG_PRE_ACCESS(ParentCheck);
REG_PRE_ACCESS(EntryA);
REG_PRE_ACCESS(EntryB);
REG_PRE_ACCESS(ChildCheck);
REG_PRE_ACCESS(Missing);
REG_ACCESS_FIELD(Route, std::uint32_t);
REG_ACCESS_FIELD(Logical, std::uint32_t);
REG_ACCESS_FIELD(Physical, std::uint32_t);
std::vector<std::string> events;
struct R : reg::RegEntityBundle {
    REG_BUNDLE(R);
    REG(VALUE, unsigned, reg::at(0));
    REG(RO, unsigned, reg::at(4).access(reg::ro));
    REG(PACKET, reg::u512, reg::at(0x40));
    REG(ARRAY, unsigned, reg::at(0x100).array(reg::dims(4), reg::strides(4)));
    REG_ACCESS_GROUP(G,
                     .members = {ARRAY},
                     .coordinates = {{Logical, 0}},
                     .derive = {reg::map_index(Logical, Physical).using_resolver(Physical)});
};
struct Shared : reg::RegEntityBundle {
    REG_BUNDLE(Shared);
    REG(VALUE, unsigned, reg::at(0x20));
};
struct Layout : reg::Bundle {
    REG_BUNDLE(Layout);
    REG_REPEAT_ENTITY(vf, R, 2);
    REG_ENTITY(shared, Shared);
    REG_LAYOUT([&] {
        const auto common = reg::view("SHARED", 0x200).map(shared);
        auto instance = [&](auto i) {
            const auto private_regs =
                reg::view("PRIVATE", 0x200).map(vf[i]).pre_access([i](const reg::RegAccessInfo&) {
                    events.push_back("I" + std::to_string(i));
                });
            return reg::view("INSTANCE", 0x200)
                .identity(1)
                .using_resolver(Route)
                .using_pre_access(ChildCheck)
                .map(private_regs)
                .map(common, 0, 10);
        };
        const auto area = reg::view("AREA", 0x1000)
                              .using_pre_access(ParentCheck)
                              .map_repeat("VF", 0x200, reg::repeat(2).stride(0x200), instance);
        return reg::address_space("ROOT")
            .map(reg::view("A", 0x1000).using_pre_access(EntryA).map(area), A)
            .map(reg::view("B", 0x1000).using_pre_access(EntryB).map(area), B);
    });
};
void ordering_aliases_and_transactions() {
    reg::RegisterBank<Layout> b(reg::space().name("ROOT"));
    auto& m = b.map();
    bool fail_route = false, info_ok = true;
    reg::RegAccessInfo saved_index;
    unsigned reads = 0, commits = 0;
    m.set_identity_resolver(Route, [&](const auto& r) -> unsigned {
        if (fail_route)
            throw std::runtime_error("route");
        return 1 - r.request_id;
    });
    m.set_access_resolver(Physical, [](const auto& i) {
        return (i.index_as(Logical) + 1) % 4;
    });
    m.set_pre_access([](const auto&) {
        events.push_back("G");
    });
    m.set_pre_access(EntryA, [](const auto&) {
        events.push_back("A");
    });
    m.set_pre_access(EntryB, [](const auto&) {
        events.push_back("B");
    });
    m.set_pre_access(ParentCheck, [](const auto&) {
        events.push_back("P");
    });
    m.set_pre_access(ChildCheck, [&](const reg::RegAccessInfo& i) {
        events.push_back("C");
        info_ok = info_ok && i.request_id() == 0 && i.resolved_id() == 1 &&
                  i.view_path.find("INSTANCE[1]") != std::string_view::npos;
        if (i.access_group == "G") {
            info_ok = info_ok && i.index.values[0] == 1 && i.mapped_as(Physical) == 1;
            saved_index = i;
        }
    });
    b->vf[1].VALUE.on_write([] {
        events.push_back("W");
    });
    b->vf[1].PACKET.on_write([&] {
        ++commits;
    });
    b->vf[1].PACKET.on_read([&] {
        ++reads;
        reg::u512 v;
        v.set_word(0, 0x12345678);
        return v;
    });
    b.finish();
    events.clear();
    CHECK(m.mmio_write(A + 0x200, 42).success());
    CHECK(events == std::vector<std::string>({"G", "A", "P", "C", "I1", "W"}) && info_ok &&
          b->vf[1].VALUE.ref() == 42);
    events.clear();
    CHECK(m.mmio_read(B + 0x200) == 42);
    CHECK(events == std::vector<std::string>({"G", "B", "P", "C", "I1"}));
    events.clear();
    CHECK(m.mmio_write(B + 0x220, 9).success());
    CHECK(events == std::vector<std::string>({"G", "B", "P", "C"}) && b->shared.VALUE.ref() == 9);
    events.clear();
    CHECK(m.mmio_write(A + 0x300, 99).success());
    CHECK(info_ok && b->vf[1].ARRAY.at(1).ref() == 99);
    events.clear();
    CHECK(m.mmio_write(A + 0x204, 1).result == reg::RegMemTxResult::Ignored && events.empty());
    CHECK(m.try_mmio_read_sized(A + 0x210, 4).result == reg::RegMemTxResult::DecodeError &&
          events.empty());
    fail_route = true;
    CHECK(m.mmio_write(A + 0x200, 1).result == reg::RegMemTxResult::DeviceError && events.empty());
    fail_route = false;
    events.clear();
    for (unsigned k = 0; k < 8; ++k)
        CHECK(m.mmio_write(A + 0x240 + k * 4, k + 1).success());
    CHECK(events.size() == 40 && commits == 0);
    CHECK(m.mmio_read(A + 0x240) == 0x12345678 && reads == 1);
    auto before = events.size();
    auto snapshot = b.save();
    (void)m.describe_layout(reg::LayoutDetail::Full);
    (void)m.explain_address(A + 0x200);
    CHECK(events.size() == before);
    b.load(snapshot);
    CHECK(events.size() == before);
    for (unsigned k = 8; k < 16; ++k)
        CHECK(m.mmio_write(B + 0x240 + k * 4, k + 1).success());
    CHECK(commits == 1);
    for (unsigned k = 1; k < 16; ++k)
        (void)m.mmio_read(B + 0x240 + k * 4);
    CHECK(reads == 1);
    CHECK(saved_index.request_id() == 0 && saved_index.resolved_id() == 1 &&
          saved_index.request_index.linear() == 0 && saved_index.index.linear() == 1 &&
          saved_index.index_as(Logical) == 0 && saved_index.mapped_as(Physical) == 1);
    frozen([&] {
        m.set_pre_access(EntryA, [](const auto&) {});
    });
    frozen([&] {
        m.clear_pre_access(EntryA);
    });
    CHECK(m.has_pre_access(EntryA) && m.has_pre_access(EntryB) && m.has_pre_access());
    events.clear();
    (void)m.mmio_read(A + 0x200);
    CHECK(events == std::vector<std::string>({"G", "A", "P", "C", "I1"}));
    events.clear();
    CHECK(m.mmio_write_sized(B + 0x202, 0xAABB, 2).success());
    CHECK(b->vf[1].VALUE.ref() == 0xAABB002A && m.mmio_read_sized(B + 0x202, 2) == 0xAABB);
    events.clear();
    b.reset();
    CHECK(events.empty() && b->vf[1].VALUE.ref() == 0);
}

struct Word : reg::RegEntityBundle {
    REG_BUNDLE(Word);
    REG(VALUE, unsigned, reg::at(0));
};
template <int Mode>
struct Overlay : reg::Bundle {
    REG_BUNDLE(Overlay);
    REG_ENTITY(low, Word);
    REG_ENTITY(high, Word);
    REG_LAYOUT([&] {
        auto lo = reg::view("LOW", 0x100).map(low).pre_access([](const auto&) {
            events.push_back("L");
        });
        auto hi = reg::view("HIGH", 0x100).map(high).pre_access([](const auto&) {
            events.push_back("H");
            if constexpr (Mode == 1)
                throw std::runtime_error("blocked");
        });
        if constexpr (Mode == 2)
            hi = hi.read_only_error_writes();
        return reg::address_space("OVERLAY").map(reg::view("PARENT", 0x100)
                                                     .pre_access([](const auto&) {
                                                         events.push_back("P");
                                                     })
                                                     .map(lo)
                                                     .map(hi, 0, 10),
                                                 0);
    });
};
void overlays_and_failures() {
    reg::RegisterBank<Overlay<0>> ok(reg::space(0x100).finalize());
    events.clear();
    CHECK(ok.map().mmio_write(0, 7).success());
    CHECK(events == std::vector<std::string>({"P", "H"}) && ok->high.VALUE.ref() == 7 &&
          ok->low.VALUE.ref() == 0);
    reg::RegisterBank<Overlay<1>> fail(reg::space(0x100));
    unsigned callbacks = 0;
    fail->high.VALUE.on_write([&] {
        ++callbacks;
    });
    events.clear();
    fail.finish();
    CHECK(fail.map().mmio_write(0, 7).result == reg::RegMemTxResult::Ignored);
    CHECK(events == std::vector<std::string>({"P", "H"}) && callbacks == 0 &&
          fail->high.VALUE.ref() == 0 && fail->low.VALUE.ref() == 0);
    CHECK(fail.map().mmio_read(0) == 0);
    reg::RegisterBank<Overlay<2>> denied(reg::space(0x100).finalize());
    events.clear();
    CHECK(denied.map().mmio_write(0, 7).result == reg::RegMemTxResult::AccessError &&
          events.empty());
}
struct Unbound : reg::Bundle {
    REG_BUNDLE(Unbound);
    REG_ENTITY(regs, Word);
    REG_LAYOUT([&] {
        return reg::address_space("MISSING").map(
            reg::view("V", 4).map(regs).using_pre_access(Missing), 0);
    });
};
struct LifetimeProbe {
    bool& active;
    bool& bad;
    unsigned& destroyed;
    ~LifetimeProbe() {
        bad = bad || active;
        ++destroyed;
    }
};
void scalar_hook_frames(bool finalized) {
    reg::RegisterBank<Unbound> b(reg::space(0x100));
    auto& m = b.map();
    auto& value = b->regs.VALUE;
    unsigned global_calls = 0, view_calls = 0, reads = 0, writes = 0, completed = 0;
    bool correct = true;
    reg::RegAccessInfo saved;
    m.set_pre_access([&, calls = 0](const reg::RegAccessInfo& i) mutable {
        global_calls = ++calls;
        correct &= i.stored_before == 10 && i.stored_after == 10 && i.address == 0 &&
                   i.resolved_address == 0 && i.index.linear() == 0 && !i.has_identity() &&
                   i.access_group.empty() && !i.is_wide();
        value.ref() = 20;
    });
    // By-value info and mutable state must work identically through full
    // and frame invocation, including alternating partial/full accesses.
    m.set_pre_access(Missing, [&, calls = 0](reg::RegAccessInfo i) mutable {
        view_calls = ++calls;
        correct &= global_calls == view_calls && value.ref() == 20 && i.stored_before == 10 &&
                   i.stored_after == 10 && i.view_path.find("V") != std::string_view::npos;
        saved = i;
        value.ref() = 30;
    });
    value.on_read([&](std::uint32_t candidate, const auto& i) -> std::optional<std::uint32_t> {
        ++reads;
        correct &= candidate == 30 && i.stored_before == 30 && i.stored_after == 30;
        value.ref() = 90;
        return std::nullopt;
    });
    value.on_read_complete([&](std::uint32_t result, const auto& i) {
        ++completed;
        correct &= result == 30 && i.stored_before == 30;
    });
    value.on_write([&](std::uint32_t old, const auto& i) {
        ++writes;
        correct &= old == 30 && i.stored_before == 30 && i.stored_after == 64;
    });
    if (finalized)
        b.finish();
    for (unsigned width : {4u, 2u, 4u, 1u, 4u}) {
        value.ref() = 10;
        CHECK(m.mmio_read_sized(0, width) == 30 && value.ref() == 90);
        CHECK(saved.size == width && saved.raw_data == 0 && saved.is_read());
        value.ref() = 10;
        CHECK(m.mmio_write_sized(0, 64, width).result == reg::RegMemTxResult::Ok);
        CHECK(saved.size == width && saved.raw_data == 64 && saved.is_write());
        CHECK(value.ref() == 64 && correct);
    }
    CHECK(global_calls == 10 && view_calls == 10 && reads == 5 && writes == 5 && completed == 5);
    if (finalized) {
        frozen([&] {
            m.set_pre_access(nullptr);
        });
        frozen([&] {
            m.clear_pre_access();
        });
        frozen([&] {
            m.clear_pre_access(Missing);
        });
        return;
    }
    m.set_pre_access(nullptr);
    CHECK(m.mmio_write(0, 99).result == reg::RegMemTxResult::Ignored && value.ref() == 64);
    m.clear_pre_access();
    void (*empty_hook)(const reg::RegAccessInfo&) = nullptr;
    m.set_pre_access(Missing, empty_hook);
    CHECK(m.mmio_read(0) == 0 && value.ref() == 64);
}
void fixed_hook_lifetime() {
    bool active = false, bad = false;
    unsigned destroyed = 0, calls = 0;
    {
        reg::RegisterBank<Unbound> b(reg::space(0x100));
        auto& m = b.map();
        auto probe = std::make_shared<LifetimeProbe>(active, bad, destroyed);
        m.set_pre_access(Missing, [probe, &m, &active, &calls](const auto&) {
            active = true;
            ++calls;
            frozen([&] {
                m.clear_pre_access(Missing);
            });
            CHECK(probe->destroyed == 0);
            active = false;
        });
        probe.reset();
        b.finish();
        CHECK(m.mmio_write(0, 1).success() && calls == 1 && destroyed == 0 && !bad);
        CHECK(m.mmio_write(0, 2).success() && calls == 2 && destroyed == 0 && !bad);
    }
    CHECK(destroyed == 1 && !bad);
}

void binding_validation() {
    reg::RegisterBank<Unbound> b(reg::space(0x100));
    bool rejected = false;
    try {
        b.finish();
    } catch (const reg::Error& e) {
        rejected = std::string_view(e.what()).find("pre_access:Missing") != std::string_view::npos;
    }
    CHECK(rejected);
    b.map().defer_pre_access(Missing);
    frozen([&] {
        b.finish();
    });
    CHECK(b.map().mmio_write(0, 1).result == reg::RegMemTxResult::Ignored &&
          b->regs.VALUE.ref() == 0);
    b.map().set_pre_access(Missing, [](const auto&) {});
    b.finish();
    CHECK(b.map().mmio_write(0, 2).success() && b->regs.VALUE.ref() == 2);
    bool duplicate = false;
    try {
        (void)reg::view("V", 4).using_pre_access(Missing).pre_access([](const auto&) {});
    } catch (const reg::Error&) {
        duplicate = true;
    }
    CHECK(duplicate);
}
} // namespace
int run() try {
    ordering_aliases_and_transactions();
    overlays_and_failures();
    binding_validation();
    fixed_hook_lifetime();
    scalar_hook_frames(false);
    scalar_hook_frames(true);
    std::cout << "PASS: selected View pre_access chains, global-parent-child order, aliases, "
                 "identity/index remap, holes/overlays, every-beat transactions, snapshot "
                 "independence, exceptions and frozen binding\n";
                 return 0;
} catch (const std::exception& e) {
    std::cerr << e.what() << '\n';
    return 1;
}
} // namespace test_view_pre_access

namespace test_init_validation {
struct Probe : reg::Bundle {
    using Bundle::Bundle;
    template <class T, class Spec>
    auto add(std::string_view name, const Spec& spec) {
        return declare<T>(name, spec);
    }
};
template <class F>
void conflict(F fn) {
    bool caught = false;
    try {
        fn();
    } catch (const reg::Error& e) {
        caught = true;
        CHECK(e.kind == reg::ErrorKind::Configuration);
        CHECK(std::string(e.what()).find("overlap") != std::string::npos);
        CHECK(std::string(e.what()).find("view_suite.cpp") != std::string::npos);
    }
    CHECK(caught);
}
void randomized(bool storage) {
    reg::RegisterMap map(0x10000, "ROOT");
    Probe p(reg::RegScope(map, 0, 0x10000, "P", {}, {}, {}, 1, 0, 0, false, storage));
    std::vector<std::pair<unsigned, unsigned>> accepted;
    std::mt19937 rng(3000);
    for (unsigned n = 0; n < 1800; ++n) {
        unsigned at = (rng() % 4096) * 4, bytes = (1 + rng() % 32) * 4;
        bool overlap = false;
        for (auto [a, b] : accepted)
            overlap |= at < a + b && a < at + bytes;
        auto before = map.entity_count();
        auto add = [&] {
            p.add<std::uint32_t>("ITEM_" + std::to_string(n),
                                 reg::at(at).array(reg::dims(bytes / 4), reg::strides(4)));
        };
        if (overlap) {
            conflict(add);
            CHECK(map.entity_count() == before);
        } else {
            add();
            accepted.emplace_back(at, bytes);
            CHECK(map.entity_count() == before + 1);
        }
    }
    map.finalize();
    auto snapshot = map.dump_state_versioned();
    CHECK(snapshot.schema.slots.size() == accepted.size());
}
void holes_and_arrays(bool storage) {
    reg::RegisterMap map(0x1000, "ROOT");
    Probe p(reg::RegScope(map, 0, 0x1000, "P", {}, {}, {}, 1, 0, 0, false, storage));
    auto even = p.add<std::uint32_t>("EVEN", reg::at(0).array(reg::dims(8), reg::strides(8)));
    auto odd = p.add<std::uint32_t>("ODD", reg::at(4).array(reg::dims(8), reg::strides(8)));
    auto matrix =
        p.add<reg::u512>("MATRIX", reg::at(0x100).array(reg::dims(2, 2), reg::strides(64, 128)));
    auto before = map.entity_count();
    conflict([&] {
        p.add<reg::u512>("PARTIAL", reg::at(0x13c));
    });
    CHECK(map.entity_count() == before);
    conflict([&] {
        // Outer span equals count * occupied despite duplicate addresses and
        // holes; this is not a contiguous array.
        p.add<std::uint32_t>("FALSE_DENSE",
                             reg::at(0x900).array(reg::dims(2, 2, 2), reg::strides(4, 4, 20)));
    });
    CHECK(map.entity_count() == before);
    conflict([&] {
        p.add<reg::u512>("SELF", reg::at(0x400).array(reg::dims(2, 2), reg::strides(32, 128)));
    });
    CHECK(map.entity_count() == before);
    conflict([&] {
        p.add<std::uint32_t>("DUPLICATE",
                             reg::at(0x800).array(reg::dims(2, 2), reg::strides(4, 4)));
    });
    CHECK(map.entity_count() == before);
    // Failed installation must not leave claims behind.
    auto reused = p.add<std::uint32_t>("REUSED", reg::at(0x400));
    reused.ref() = 19;
    even.at(7).ref() = 7;
    odd.at(7).ref() = 9;
    matrix.at(1, 1).ref() = reg::u512(42);
    map.finalize();
    auto saved = map.dump_state_versioned();
    map.reset();
    map.restore_state_versioned(saved);
    CHECK(even.at(7).ref() == 7 && odd.at(7).ref() == 9 && reused.ref() == 19 &&
          matrix.at(1, 1).ref() == reg::u512(42));
    if (!storage) {
        CHECK(map.mmio_read(56) == 7 && map.mmio_read(60) == 9 && map.mmio_read(0x400) == 19);
    }
}
void contiguous_claims(bool storage) {
    reg::RegisterMap map(0x1000, "ROOT");
    Probe p(reg::RegScope(map, 0, 0x1000, "P", {}, {}, {}, 1, 0, 0, false, storage));
    auto transposed = p.add<std::uint32_t>(
        "TRANSPOSED", reg::at(0x100).array(reg::dims(3, 2), reg::strides(4, 12)));
    auto adjacent = p.add<std::uint32_t>("ADJACENT", reg::at(0x118));
    conflict([&] {
        p.add<std::uint32_t>("MIDDLE", reg::at(0x108));
    });
    conflict([&] {
        p.add<std::uint32_t>("EXTENDS_INTO_ARRAY",
                             reg::at(0xfc).array(reg::dims(2), reg::strides(4)));
    });
    transposed.at(2, 1).ref() = 43;
    adjacent.ref() = 44;
    map.finalize();
    CHECK(transposed.at(2, 1).ref() == 43 && adjacent.ref() == 44);
    if (!storage)
        CHECK(map.mmio_read(0x114) == 43 && map.mmio_read(0x118) == 44);
}
int run() try {
    for (bool storage : {false, true}) {
        randomized(storage);
        holes_and_arrays(storage);
        contiguous_claims(storage);
    }
    std::cout << "PASS: interval claims, arbitrary order, holes, wide/transposed overlaps, failed "
                 "install, snapshot\n";
                 return 0;
} catch (const std::exception& e) {
    std::cerr << e.what() << '\n';
    return 1;
}
} // namespace test_init_validation

int main() {
    if (int rc = test_entity_view::run())
        return rc;
    if (int rc = test_view_validation::run())
        return rc;
    if (int rc = test_view_pre_access::run())
        return rc;
    if (int rc = test_init_validation::run())
        return rc;
    return 0;
}
