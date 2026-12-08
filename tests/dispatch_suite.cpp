#include <regfw/regfw.hpp>
#include <iostream>
#include <stdexcept>
#include <array>
#include <vector>

#define CHECK(...)                                                                                 \
    do {                                                                                           \
        if (!(__VA_ARGS__))                                                                        \
            throw std::runtime_error(std::string("line ") + std::to_string(__LINE__) + ": " +      \
                                     #__VA_ARGS__);                                                \
    } while (false)

namespace test_index_mapping {
namespace {
constexpr std::uint32_t VF_DOMAIN = 1;
REG_ACCESS_FIELD(VlPool, std::uint32_t);
REG_ACCESS_FIELD(LPool, std::uint32_t);
REG_ACCESS_FIELD(VfRoute, std::uint32_t);
union Word {
    std::uint32_t u32;
    struct {
        std::uint32_t value : 16, reserved : 16;
    } bits;
};

struct BusinessRegs : reg::RegEntityBundle {
    REG_BUNDLE(BusinessRegs);
    REG(QUEUE, Word, reg::at(0).array(reg::dims(2, 4), reg::strides(0x20, 4)));
    REG(POOL_CONFIG, Word, reg::at(0x80).array(reg::dims(2, 4), reg::strides(0x20, 4)));
    REG(UNAFFECTED, Word, reg::at(0x100).array(reg::dims(2, 4), reg::strides(0x20, 4)));
    REG(COUNTER, Word, reg::at(0x180).array(reg::dims(4), reg::strides(4)));

    REG_ACCESS_GROUP(VF_POOL_2D,
                     .members = {QUEUE, POOL_CONFIG},
                     .coordinates = {{VlPool, 1}},
                     .derive = {
                         reg::map_index(VlPool, LPool)
                             .when(reg::identity_domain(VF_DOMAIN))
                             .using_resolver(LPool)
                             .otherwise(reg::passthrough(VlPool)),
                     });
    REG_ACCESS_GROUP(VF_POOL_1D,
                     .members = {COUNTER},
                     .coordinates = {{VlPool, 0}},
                     .derive = {
                         reg::map_index(VlPool, LPool)
                             .when(reg::identity_domain(VF_DOMAIN))
                             .using_resolver(LPool)
                             .otherwise(reg::passthrough(VlPool)),
                     });
};
struct DeviceLayout : reg::Bundle {
    REG_BUNDLE(DeviceLayout);
    REG_ENTITY(pf, BusinessRegs);
    REG_REPEAT_ENTITY(vf, BusinessRegs, 8);
    REG_LAYOUT([&] {
        return reg::address_space("DEVICE")
            .map(reg::view("PF", 0x200).map(pf), 0)
            .map_repeat("VF", 0x1000, reg::repeat(vf.size()).stride(0x200), [&](auto i) {
                return reg::view("INSTANCE", 0x200)
                    .map(vf[i])
                    .identity(VF_DOMAIN)
                    .using_resolver(VfRoute);
            });
    });
};
struct Device {
    reg::RegisterBank<DeviceLayout> bank;
    unsigned calls{}, last_vf = 99;
    bool redirect = false, called = false;
    Device() {
        bank.init(reg::space(0x3000).name("INDEX_MAPPING"));
        bank.map().set_identity_resolver(VfRoute, [this](const auto& r) {
            return redirect && r.request_id == 2 ? 6u : r.request_id;
        });
        bank.map().set_access_resolver(LPool,
                                       [this](const reg::RegAccessInfo& info) -> std::uint32_t {
                                           ++calls;
                                           last_vf = info.resolved_id();
                                           return (info.index_as(VlPool) + 1) % 4;
                                       });
        bank->vf[6].QUEUE.on_write([this](const auto& info) {
            if (!redirect)
                return;
            CHECK(info.request_id() == 2 && info.resolved_id() == 6);
            CHECK(info.index_as(VlPool) == 2 && info.mapped_as(LPool) == 3);
            const auto [row, pool] = info.index.get();
            CHECK(row == 1 && pool == 3);
            called = true;
        });
        bank.finish();
    }
};
} // namespace
int run() {
    Device device;
    auto& bank = device.bank;
    auto& map = bank.map();
    for (unsigned vf = 0; vf < 8; ++vf) {
        const auto base = 0x1000 + vf * 0x200;
        CHECK(map.mmio_write(base + 0x28, 10 + vf).success()); // QUEUE[1,2] -> [1,3]
        CHECK(bank->vf[vf].QUEUE.at(1, 3).u32 == 10 + vf);
        CHECK(bank->vf[vf].QUEUE.at(1, 2).u32 == 0);
        CHECK(map.mmio_write(base + 0xA8, 20 + vf).success());
        CHECK(bank->vf[vf].POOL_CONFIG.at(1, 3).u32 == 20 + vf);
        CHECK(map.mmio_write(base + 0x128, 30 + vf).success());
        CHECK(bank->vf[vf].UNAFFECTED.at(1, 2).u32 == 30 + vf);
        CHECK(bank->vf[vf].UNAFFECTED.at(1, 3).u32 == 0);
        CHECK(map.mmio_write(base + 0x188, 40 + vf).success());
        CHECK(bank->vf[vf].COUNTER.at(3).u32 == 40 + vf);
    }
    CHECK(device.calls == 24);
    CHECK(map.mmio_write(0x28, 77).success()); // PF bypasses the resolver.
    CHECK(bank->pf.QUEUE.at(1, 2).u32 == 77 && device.calls == 24);
    device.redirect = true;
    CHECK(map.mmio_write(0x1000 + 2 * 0x200 + 0x28, 99).success());
    CHECK(device.called && device.last_vf == 6 && bank->vf[6].QUEUE.at(1, 3).u32 == 99);
    std::cout << "PASS: declarative selective 1D/2D index rules, 8 VFs, PF passthrough and VF "
                 "remap ordering\n";
    return 0;
}
} // namespace test_index_mapping

namespace test_read_callbacks {
union Status {
    std::uint32_t u32;
    struct {
        std::uint32_t count : 16, reserved : 16;
    } bits;
};
union WideStatus {
    std::uint32_t u32[16];
};
int run() {
    reg::RegisterMap map;
    map.init(4096, "READS");
    auto status = map.create_reg<Status>(0, "STATUS", reg::at(0).reset(5));
    bool use_model = true;
    unsigned busy_count = 42, calls = 0;
    status.on_read([&]() -> std::optional<Status> {
        ++calls;
        if (!use_model)
            return std::nullopt;
        Status value{};
        value.bits.count = busy_count;
        return value;
    });
    auto rc = map.create_reg<Status>(4, "RC", reg::at(0).reset(9).access(reg::rc));
    rc.on_read([](Status candidate, const auto& info) -> std::optional<Status> {
        CHECK(candidate.u32 == 9 && info.stored_after == 0);
        return std::nullopt;
    });
    auto direct = map.create_reg<Status>(8, "DIRECT");
    direct.on_read([] {
        Status v{};
        v.u32 = 17;
        return v;
    });
    auto notification = map.create_reg<Status>(12, "NOTIFY", reg::at(0).reset(3));
    unsigned notified = 0;
    notification.on_read([&] {
        ++notified;
    });
    auto wide = map.create_reg<WideStatus>(0x100, "WIDE");
    WideStatus model{};
    model.u32[0] = 0x11223344;
    model.u32[15] = 0xaabbccdd;
    unsigned snapshots = 0, completed = 0;
    wide.on_read([&]() -> std::optional<WideStatus> {
        ++snapshots;
        return model;
    });
    // Optional completion side effect. Most registers need only on_read.
    wide.on_read_complete([&](WideStatus snapshot, const auto&) {
        CHECK(snapshot.u32[0] == 0x11223344 && snapshot.u32[15] == 0xaabbccdd);
        ++completed;
    });
    auto split = map.create_reg<std::uint64_t>(
        0x200, "SPLIT", reg::at(0).transaction(reg::TransactionPolicy::LOW_TO_HIGH));
    unsigned split_calls = 0;
    split.on_read([&]() -> std::optional<std::uint64_t> {
        ++split_calls;
        return 0xaabbccdd11223344ull;
    });
    auto indexed = map.create_reg<Status>(
        0x300, "ARRAY", reg::at(0).array(reg::dims(2, 3), reg::strides(0x20, 4)));
    indexed.on_read([](const auto& info) -> std::optional<Status> {
        auto [i, j] = info.index.get();
        Status v{};
        v.u32 = i * 10 + j;
        return v;
    });
    auto failure = map.create_reg<Status>(0x400, "FAIL");
    failure.on_read([]() -> Status {
        throw reg::Error("model unavailable");
    });
    bool rejected = false;
    try {
        status.on_read([] {
            return Status{};
        });
        return 0;
    } catch (const reg::Error&) {
        rejected = true;
    }
    CHECK(rejected);
    map.finalize();
    CHECK(map.mmio_read(0) == 42 && calls == 1 && status.u32 == 5);
    use_model = false;
    CHECK(map.mmio_read(0) == 5 && calls == 2);
    CHECK(map.mmio_read(4) == 9 && rc.u32 == 0);
    CHECK(map.mmio_read(8) == 17);
    CHECK(map.mmio_read(12) == 3 && notified == 1);
    CHECK(map.mmio_read_sized(0x100, 8) == 0x11223344 && snapshots == 1 && completed == 0);
    model.u32[15] = 0x99999999;
    CHECK(map.mmio_read_sized(0x138, 8) == 0xaabbccdd00000000ull && snapshots == 1 &&
          completed == 1);
    CHECK(wide.u32[0] == 0); // Returned snapshot does not overwrite backing storage.
    CHECK(map.mmio_read(0x200) == 0x11223344 && map.mmio_read(0x204) == 0xaabbccdd &&
          split_calls == 1);
    CHECK(map.mmio_read(0x328) == 12);
    CHECK(map.try_mmio_read_sized(0x400, 4).success() &&
          map.mmio_read(0x400) == reg::REG_READ_CALLBACK_ERROR_MAGIC);
    std::cout << "PASS: unified on_read, optional/nullopt, direct/void callbacks, RC behavior, "
                 "wide snapshots, 64-bit transactions and typed indices\n";
    return 0;
}
} // namespace test_read_callbacks

namespace test_dispatch_index {
namespace {
constexpr std::uint64_t BASE = 0x10000000000ULL, STEP = 1ULL << 38, HIGH = 0xfffffff000000000ULL;
struct Values : reg::RegEntityBundle {
    REG_BUNDLE(Values);
    REG(GRID, std::uint32_t, reg::at(0).array(reg::dims(128), reg::strides(4)));
};
struct Layout : reg::Bundle {
    REG_BUNDLE(Layout);
    REG_ENTITY(values, Values);
    REG_LAYOUT([&] {
        auto v = reg::view("PAGE", 4096).map(values).reserve(512, 4);
        auto root = reg::address_space("SPARSE");
        for (unsigned i = 0; i < 128; ++i)
            root = root.map(i % 7 == 0 ? v.read_only_ignore_writes() : v, BASE + i * STEP);
        return root.map(v, HIGH);
    });
};
} // namespace
int run() try {
    reg::RegisterBank<Layout> bank(reg::space().name("INDEX"));
    auto& m = bank.map();
    unsigned events = 0, pre = 0;
    bool correct = true, observe = false, pre_enabled = false, read_adjust = false;
    bank->values.GRID.on_write([&](const reg::RegAccessInfo& i) {
        if (!observe)
            return;
        ++events;
        correct &= i.address == BASE + STEP + 4 && i.index.linear() == 1 && i.stored_after == 55;
    });
    m.set_pre_access([&](const auto&) {
        if (pre_enabled)
            ++pre;
    });
    bank->values.GRID.on_read([&](std::uint32_t v, const auto& i) {
        if (read_adjust)
            correct &= i.index.get() == 1;
        return v + unsigned(read_adjust);
    });
    bank.finish();
    for (unsigned i = 0; i < 128; ++i) {
        const auto a = BASE + i * STEP + i * 4;
        const auto previous = bank->values.GRID.at(i).ref();
        auto w = m.mmio_write(a, 1000 + i);
        CHECK(w.result == (i % 7 == 0 ? reg::RegMemTxResult::Ignored : reg::RegMemTxResult::Ok));
        CHECK(m.mmio_read(HIGH + i * 4) == (i % 7 == 0 ? previous : 1000 + i));
        CHECK(m.try_mmio_read_sized(BASE + i * STEP + 512, 4).result ==
              reg::RegMemTxResult::DecodeError);
        CHECK(m.try_mmio_read_sized(BASE + i * STEP + 4096, 4).result ==
              reg::RegMemTxResult::DecodeError);
    }
    auto saved = bank.save();
    m.mmio_write(HIGH, 77);
    bank.load(saved);
    CHECK(m.mmio_read(HIGH) == 0);
    observe = true;
    CHECK(m.mmio_write(BASE + STEP + 4, 55).success() && events == 1 && correct);
    pre_enabled = true;
    CHECK(m.mmio_read(BASE + STEP + 4) == 55 && pre == 1);
    pre_enabled = false;
    read_adjust = true;
    CHECK(m.mmio_read(BASE + STEP + 4) == 56 && correct && pre == 1);
    bank->values.GRID.reset();
    CHECK(bank->values.GRID.at(1).ref() == 0);
    std::cout << "PASS: frozen page collisions/misses, sparse high aliases, permissions, late "
                 "callbacks/hooks and restore\n";
                 return 0;
} catch (const std::exception& e) {
    std::cerr << e.what() << '\n';
    return 1;
}
} // namespace test_dispatch_index

namespace test_resolver_lifetime {
namespace {
REG_ACCESS_FIELD(Route, std::uint32_t);
REG_ACCESS_FIELD(L, std::uint32_t);
REG_ACCESS_FIELD(P, std::uint32_t);
struct Words : reg::RegEntityBundle {
    REG_BUNDLE(Words);
    REG(X, std::uint32_t, reg::at(0).array(reg::dims(2), reg::strides(4)));
    REG_STATIC_INDEX(Index, X, L, P, 0);
};
template <bool Named>
struct Device : reg::Bundle {
    REG_BUNDLE(Device);
    REG_REPEAT_ENTITY(vf, Words, 2);
    REG_LAYOUT([](auto layout) {
        return layout.address_space("LIFE").map_repeat(
            "VF", 0, reg::repeat(2).stride(64), [&](auto i) {
                auto v = layout.view("V", 64).identity(1).map(layout.vf[i]);
                if constexpr (Named)
                    return v.using_resolver(Route);
                else
                    return v;
            });
    });
};
REG_PRE_ACCESS(UnusedHook);
struct Probe {
    unsigned& destroyed;
    ~Probe() {
        ++destroyed;
    }
};
template <class F>
void frozen(F action) {
    bool rejected = false;
    try {
        action();
    } catch (const reg::Error& e) {
        rejected = e.kind == reg::ErrorKind::Configuration;
    }
    CHECK(rejected);
}
template <bool Named>
void exercise(unsigned width, bool hook, bool throwing) {
    unsigned destroyed = 0, index_calls = 0, writes = 0, reads = 0, hooks = 0;
    bool fail = throwing, redirect = false;
    reg::RegisterBank<Device<Named>> b(reg::space(128));
    auto& m = b.map();
    auto bind_id = [&](auto f) {
        if constexpr (Named)
            m.set_identity_resolver(Route, std::move(f));
        else
            m.set_identity_resolver(std::move(f));
    };
    auto clear_id = [&] {
        if constexpr (Named)
            m.clear_identity_resolver(Route);
        else
            m.clear_identity_resolver();
    };
    // Configuration can replace a function before finish; no invocation retains it.
    auto retired = std::make_shared<Probe>(destroyed);
    bind_id([retired](const auto& r) {
        return r.request_id;
    });
    retired.reset();
    auto identity = std::make_shared<Probe>(destroyed);
    std::weak_ptr<Probe> identity_weak = identity;
    bind_id([&, identity](const auto& r) {
        CHECK(!identity_weak.expired());
        return r.request_id ^ unsigned(redirect);
    });
    identity.reset();
    CHECK(destroyed == 1);
    auto index = std::make_shared<Probe>(destroyed);
    std::weak_ptr<Probe> index_weak = index;
    m.set_access_resolver(P, [&, index](const auto& i) {
        ++index_calls;
        CHECK(!index_weak.expired());
        if (fail)
            throw std::runtime_error("index failure");
        return i.index_as(L);
    });
    index.reset();
    if (hook)
        m.set_pre_access([&](const auto&) {
            ++hooks;
        });
    m.set_pre_access(UnusedHook, [](const auto&) {});
    for (unsigned i = 0; i < 2; ++i) {
        b->vf[i].X.on_write([&] {
            ++writes;
        });
        b->vf[i].X.on_read([&](std::uint32_t value, const auto&) {
            ++reads;
            return value;
        });
    }
    b.finish();
    b.finish(); // Idempotent; it does not reopen registration.
    frozen(clear_id);
    frozen([&] {
        bind_id([](const auto& r) {
            return r.request_id;
        });
    });
    frozen([&] {
        m.clear_access_resolver(P);
    });
    frozen([&] {
        m.set_access_resolver(P, [](const auto&) {
            return 0u;
        });
    });
    frozen([&] {
        m.clear_pre_access();
    });
    frozen([&] {
        m.set_pre_access([](const auto&) {});
    });
    frozen([&] {
        m.clear_pre_access(UnusedHook);
    });
    frozen([&] {
        m.set_pre_access(UnusedHook, [](const auto&) {});
    });
    frozen([&] {
        b->vf[0].X.on_read_complete([] {});
    });
    auto first = m.mmio_write_sized(0, 37, width);
    CHECK(first.result == (throwing ? reg::RegMemTxResult::DeviceError : reg::RegMemTxResult::Ok));
    CHECK(writes == unsigned(!throwing) && destroyed == 1);
    fail = false;
    CHECK(m.mmio_write_sized(0, 49, width).success());
    CHECK(m.mmio_read_sized(0, width) == 49 && reads == 1 && index_calls == 3);
    redirect = true; // Frozen function bindings do not freeze resolver results.
    CHECK(m.mmio_write_sized(0, 61, width).success());
    CHECK(b->vf[1].X.at(0).ref() == 61 && b->vf[0].X.at(0).ref() == 49);
    CHECK(hooks == (hook ? 4u - unsigned(throwing) : 0u));
    auto saved = b.save();
    b.reset();
    b.load(saved);
    CHECK(m.mmio_read_sized(0, width) == 61);
    CHECK(!identity_weak.expired() && !index_weak.expired() && destroyed == 1);
    b.clear();
    CHECK(identity_weak.expired() && index_weak.expired() && destroyed == 3);
}
// A resolver may change storage. pre_access sees the request's saved value if
// the index is unchanged, or the newly selected value if the index changes.
void index_observation(bool finished, bool light, unsigned width) {
    reg::RegisterBank<Device<true>> bank(reg::space(128));
    auto& map = bank.map();
    auto& words = bank->vf[1].X;
    map.set_identity_resolver(Route, [](const auto&) {
        return 1u;
    });
    unsigned selected = 1;
    unsigned calls = 0;
    reg::RegAccessInfo resolver, pre, write;
    auto convert = [&](std::uint32_t vf, reg::RegData logical) {
        ++calls;
        CHECK(vf == 1 && logical == 1);
        words.at(1).ref() = 33;
        words.at(0).ref() = 44;
        return selected;
    };
    if (light)
        map.set_access_resolver(P, convert);
    else
        map.set_access_resolver(P, [&](const reg::RegAccessInfo& i) {
            resolver = i;
            return convert(i.resolved_id(), i.index_as(L));
        });
    map.set_pre_access([&](const reg::RegAccessInfo& i) {
        pre = i;
        words.at(selected).ref() = 55;
    });
    words.on_write([&](const reg::RegAccessInfo& i) {
        write = i;
    });
    if (finished)
        bank.finish();
    for (const auto result : {1u, 0u}) {
        selected = result;
        words.at(1).ref() = 22;
        CHECK(map.mmio_write_sized(4, 0xab, width).success());
        if (!light) {
            CHECK(resolver.stored_before == 22 && resolver.index.linear() == 1);
            CHECK(resolver.index_as(L) == 1 && resolver.request_id() == 0 &&
                  resolver.resolved_id() == 1);
        }
        CHECK(pre.stored_before == (selected == 1 ? 22u : 44u));
        CHECK(pre.index.linear() == selected && pre.request_index.linear() == 1 &&
              pre.index_as(L) == 1 && pre.mapped_as(P) == selected);
        CHECK(write.stored_before == 55 && write.stored_after == 0xab &&
              words.at(selected).ref() == 0xab);
    }
    CHECK(calls == 2);
}

// The second coordinate is narrowed to uint8_t before the named mapping sees
// it. An un-routed register supplies its source instance, or zero when absent.
REG_ACCESS_FIELD(Column, std::uint8_t);
void light_without_identity(std::optional<std::uint32_t> instance) {
    reg::RegisterMap map(4096, "NO_IDENTITY");
    auto words = map.create_reg<std::uint32_t>(
        0, "WORDS", reg::at(0).array(reg::dims(2, 260), reg::strides(1040, 4)), instance);
    reg::Groups groups;
    groups.group("TABLE",
                 reg::AccessGroupSpec{
                     .members = {words},
                     .coordinates = {{L, 0}, {Column, 1}},
                     .derive = {reg::map_index(Column, P).using_resolver(P)}});
    groups.install();
    unsigned calls = 0;
    int output = 7;
    map.set_access_resolver(P, [&](std::uint32_t vf, reg::RegData logical) {
        ++calls;
        CHECK(vf == instance.value_or(0) && logical == 2);
        if (output == -2)
            throw std::runtime_error("device error");
        return output;
    });
    map.finalize();
    const auto address = 1040u + 258u * 4u;
    CHECK(map.mmio_write(address, 77).success() && words.at(1, 7).ref() == 77);
    CHECK(map.mmio_read_sized(address, 2) == 77);
    for (auto invalid : {260, -1, -2}) {
        output = invalid;
        const auto result = map.mmio_write(address, 91);
        CHECK(result.result == (invalid == -2 ? reg::RegMemTxResult::DeviceError
                                              : reg::RegMemTxResult::AccessError));
    }
    CHECK(calls == 5 && words.at(1, 7).ref() == 77 && words.at(1, 258).ref() == 0);
}

struct BothResolverForms {
    unsigned& rich;
    unsigned& light;
    std::uint32_t operator()(const reg::RegAccessInfo& i) {
        ++rich;
        return i.index_as(L);
    }
    std::uint32_t operator()(std::uint32_t, reg::RegData) {
        ++light;
        return 0;
    }
};
void prefer_existing_signature() {
    reg::RegisterBank<Device<true>> bank(reg::space(128));
    bank.map().set_identity_resolver(Route, [](const auto& r) {
        return r.request_id;
    });
    unsigned rich = 0, light = 0;
    bank.map().set_access_resolver(P, BothResolverForms{rich, light});
    bank.finish();
    CHECK(bank.map().mmio_write(4, 17).success());
    CHECK(bank->vf[0].X.at(1).ref() == 17 && rich == 1 && light == 0);
}

void registration_from_callback_is_rejected() {
    reg::RegisterBank<Device<true>> b(reg::space(128));
    auto& m = b.map();
    unsigned rejected = 0;
    m.set_identity_resolver(Route, [&](const auto& request) {
        frozen([&] {
            m.clear_identity_resolver(Route);
        });
        ++rejected;
        return request.request_id;
    });
    m.set_access_resolver(P, [&](const auto& info) {
        frozen([&] {
            m.clear_access_resolver(P);
        });
        ++rejected;
        return info.index_as(L);
    });
    b.finish();
    CHECK(m.mmio_write(0, 77).success() && rejected == 2);
    CHECK(m.mmio_read(0) == 77 && rejected == 4);
}
} // namespace
int run() try {
    for (unsigned width : {1u, 2u, 4u})
        for (bool hook : {false, true})
            for (bool throwing : {false, true}) {
                exercise<false>(width, hook, throwing);
                exercise<true>(width, hook, throwing);
            }
    for (bool finished : {false, true}) {
        for (bool light : {false, true})
            for (unsigned width : {1u, 2u, 4u})
                index_observation(finished, light, width);
    }
    prefer_existing_signature();
    registration_from_callback_is_rejected();
    light_without_identity({});
    light_without_identity(7u);
    std::cout << "PASS: fixed resolver ownership, pre-finish replacement, frozen bindings, "
                 "mutable results, exceptions, full/frame paths and snapshot restore\n";
                 return 0;
} catch (const std::exception& e) {
    std::cerr << e.what() << '\n';
    return 1;
}
} // namespace test_resolver_lifetime

int main() {
    if (int rc = test_index_mapping::run())
        return rc;
    if (int rc = test_read_callbacks::run())
        return rc;
    if (int rc = test_dispatch_index::run())
        return rc;
    if (int rc = test_resolver_lifetime::run())
        return rc;
    return 0;
}
