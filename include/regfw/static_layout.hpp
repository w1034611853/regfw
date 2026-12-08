#pragma once
#include "declarations.hpp"
#include "detail/static_plan.hpp"
#include "detail/formula_plan.hpp"
// This header provides the compiled-layout machinery: flip the entry marker
// consumed by the REG_LAYOUT/REG_LAYOUT_IMPL assertions.
#undef REGFW_COMPILED_LAYOUT_ENTRY
#define REGFW_COMPILED_LAYOUT_ENTRY 1
#include <tuple>
#include <vector>
namespace reg {
template <class... Children>
class StaticView;
namespace detail {
template <class T>
struct StaticMemberPointer;
template <class T>
struct StaticMemberPointer<const T> : StaticMemberPointer<T> {};
template <class C, class V>
struct StaticMemberPointer<V C::*> {
    using Owner = C;
    using Value = V;
};
template <class T>
struct StaticRepeatType {
    using Value = T;
    static constexpr std::size_t count = 0;
};
template <class B, std::size_t N>
struct StaticRepeatType<RepeatBundle<B, N>> {
    using Value = B;
    static constexpr std::size_t count = N;
};
template <auto... M>
struct StaticPath;
template <auto First, auto... Rest>
struct StaticPath<First, Rest...> {
    using Root = typename StaticMemberPointer<decltype(First)>::Owner;
    template <auto M>
    using Append = StaticPath<First, Rest..., M>;
    template <class Current, auto Member, auto... More>
    static decltype(auto)
    walk(Current& current, const std::array<std::uint32_t, MAX_REG_DIMS>& s, unsigned& at) {
        auto& value = current.*Member;
        using V = std::remove_cvref_t<decltype(value)>;
        auto select = [&]() -> decltype(auto) {
            if constexpr (StaticRepeatType<V>::count)
                return value[s[at++]];
            else
                return (value);
        };
        if constexpr (sizeof...(More))
            return walk<std::remove_reference_t<decltype(select())>, More...>(select(), s, at);
        else
            return select();
    }
    static const Bundle* bundle(void* root, const std::array<std::uint32_t, MAX_REG_DIMS>& s) {
        unsigned at = 0;
        return &walk<Root, First, Rest...>(*static_cast<Root*>(root), s, at);
    }
};
template <class T, auto... M>
struct StaticPathType;
template <class T>
struct StaticPathType<T> {
    using Value = T;
};
template <class T, auto First, auto... Rest>
struct StaticPathType<T, First, Rest...> {
    using V = typename StaticMemberPointer<decltype(First)>::Value;
    using Value = typename StaticPathType<typename StaticRepeatType<V>::Value, Rest...>::Value;
};
template <auto Last, auto... Rest>
constexpr auto static_last_member() {
    if constexpr (sizeof...(Rest))
        return static_last_member<Rest...>();
    else
        return Last;
}
template <auto Member>
constexpr std::string_view static_member_name() {
    using Owner = typename StaticMemberPointer<decltype(Member)>::Owner;
    return Owner::template _regfw_static_member<Owner>(
        std::integral_constant<decltype(Member), Member>{});
}
template <auto... M>
struct StaticTarget {
    using Path = StaticPath<M...>;
    using Root = typename Path::Root;
    using Value = typename StaticPathType<Root, M...>::Value;
    std::array<std::uint32_t, MAX_REG_DIMS> selectors{};
    unsigned selected{};
    constexpr auto at(std::uint32_t index) const {
        auto out = *this;
        if (out.selected == MAX_REG_DIMS)
            throw "static target selector depth exceeded";
        out.selectors[out.selected++] = index;
        return out;
    }
};
template <class T>
struct StaticMount {
    T value;
    std::uint64_t offset;
    std::int32_t priority;
};
template <class T>
struct StaticRepeatMount {
    std::string_view name;
    RepeatSpec repeat;
    std::vector<T> values;
};
struct StaticReserved {
    std::string_view name = "RESERVED";
    std::uint64_t size;
};
struct StaticViewOptions {
    std::string_view name;
    std::uint64_t size{};
    AliasAccessPolicy policy;
    AccessRouteKind route = AccessRouteKind::Direct;
    std::optional<std::uint32_t> domain;
    const void* resolver_key{};
    std::string_view resolver_name;
    const void* pre_key{};
    std::string_view pre_name;
    std::source_location location;
    std::string_view resolver_type{}, pre_type{};
};
} // namespace detail
template <auto... Member>
constexpr auto target() {
    return detail::StaticTarget<Member...>{};
}
// Layout composition retains the public constexpr-friendly DSL, but expands
// once into StaticScopes and delegates register geometry/plan generation to
// non-template native code in formula.cpp.
template <class... Children>
class StaticView {
  public:
    detail::StaticViewOptions options;
    std::tuple<Children...> children;
    constexpr explicit StaticView(detail::StaticViewOptions value, std::tuple<Children...> c = {})
        : options(value), children(std::move(c)) {
    }
    template <class T>
    constexpr auto map(T target, std::uint64_t offset = 0, std::int32_t priority = 0) const {
        if constexpr (requires { target._regfw_target(); })
            return map(target._regfw_target(), offset, priority);
        else {
            using M = detail::StaticMount<T>;
            return StaticView<Children..., M>(
                options,
                std::tuple_cat(children, std::tuple{M{std::move(target), offset, priority}}));
        }
    }
    template <class F>
    constexpr auto map_repeat(std::string_view name,
                              std::uint64_t offset,
                              RepeatSpec spec,
                              F factory,
                              std::int32_t priority = 0) const {
        using T = decltype(factory(std::size_t{}));
        detail::StaticRepeatMount<T> repeat{name, spec, {}};
        if (!spec.count || spec.count > UINT32_MAX || !spec.stride_bytes ||
            spec.count > UINT64_MAX / spec.stride_bytes)
            throw "invalid static repeat";
        repeat.values.reserve(spec.count);
        for (std::size_t i = 0; i < spec.count; ++i)
            repeat.values.push_back(factory(i));
        return map(std::move(repeat), offset, priority);
    }
    constexpr auto
    reserve(std::uint64_t offset, std::uint64_t size, std::int32_t priority = 0) const {
        return map(detail::StaticReserved{"RESERVED", size}, offset, priority);
    }
    constexpr auto identity(std::uint32_t domain) const {
        auto out = *this;
        out.options.domain = domain;
        return out;
    }
    template <class Tag, class V>
    constexpr auto using_resolver(FieldKey<Tag, V> key) const {
        static_assert(std::same_as<V, std::uint32_t>);
        auto out = *this;
        out.options.resolver_key = key.id();
        out.options.resolver_name = key.name;
        out.options.resolver_type = detail::callback_type_name<FieldKey<Tag, V>>();
        return out;
    }
    template <class Tag>
    constexpr auto using_pre_access(PreAccessKey<Tag> key) const {
        if (!options.pre_type.empty())
            throw "duplicate static pre_access";
        auto out = *this;
        out.options.pre_key = key.id();
        out.options.pre_name = key.name;
        out.options.pre_type = detail::callback_type_name<PreAccessKey<Tag>>();
        return out;
    }
    constexpr auto read_only_ignore_writes() const {
        auto out = *this;
        out.options.policy = AliasAccessPolicy::READ_ONLY_IGNORE_WRITES;
        return out;
    }
    constexpr auto read_only_error_writes() const {
        auto out = *this;
        out.options.policy = AliasAccessPolicy::READ_ONLY_ERROR_WRITES;
        return out;
    }
    constexpr auto vf_to_pf() const {
        auto out = *this;
        out.options.route = AccessRouteKind::VfToPf;
        return out;
    }
    constexpr auto pf_to_vf() const {
        auto out = *this;
        out.options.route = AccessRouteKind::PfToVf;
        return out;
    }
};
constexpr auto static_view(std::string_view name,
                           std::uint64_t size,
                           std::source_location at = std::source_location::current()) {
    return StaticView<>(
        detail::StaticViewOptions{name, size, {}, AccessRouteKind::Direct, {}, {}, {}, {}, {}, at});
}
constexpr auto static_address_space(std::string_view name,
                                    std::source_location at = std::source_location::current()) {
    return static_view(name, UINT64_MAX & ~std::uint64_t{3}, at);
}
namespace detail {
struct StaticScopeFlattener {
    std::string_view root_type;
    struct RepeatContext {
        bool active{};
        std::uint64_t count{}, stride{}, index{};
    } next_repeat;
    std::vector<StaticScope> scopes;

    static void fit(std::uint64_t offset, std::uint64_t size, std::uint64_t parent) {
        if (!size || offset % 4 || size % 4 || offset > parent || size > parent - offset)
            throw "static view outside parent/unaligned";
    }
    std::uint32_t scope(StaticViewOptions o,
                        std::uint64_t offset,
                        std::int32_t priority,
                        std::uint32_t parent,
                        bool mapping = false,
                        bool reserved = false) {
        fit(offset,
            o.size,
            parent == STATIC_NONE ? UINT64_MAX & ~std::uint64_t{3} : scopes[parent].size);
        if (o.name.empty() || (!o.resolver_type.empty() && !o.domain))
            throw "invalid static view name/resolver";
        StaticScope s;
        s.name = o.name;
        s.base = offset + (parent == STATIC_NONE ? 0 : scopes[parent].base);
        s.size = o.size;
        s.parent = parent;
        s.priority = priority;
        s.mapping = mapping;
        s.reserved = reserved;
        s.policy = o.policy;
        s.route = o.route;
        s.domain = o.domain;
        s.resolver_key = o.resolver_key;
        s.resolver_name = o.resolver_name;
        s.resolver_type = o.resolver_type;
        s.pre_key = o.pre_key;
        s.pre_name = o.pre_name;
        s.pre_type = o.pre_type;
        s.location = o.location;
        if (parent != STATIC_NONE) {
            s.instance = scopes[parent].instance;
            s.repeat_count = scopes[parent].repeat_count;
            s.repeat_stride = scopes[parent].repeat_stride;
            s.repeat_index = scopes[parent].repeat_index;
            if (s.route == AccessRouteKind::Direct)
                s.route = scopes[parent].route;
        }
        if (next_repeat.active) {
            s.repeated = true;
            s.instance = next_repeat.index;
            s.repeat_count = next_repeat.count;
            s.repeat_stride = next_repeat.stride;
            s.repeat_index = next_repeat.index;
            next_repeat.active = false;
        }
        const auto result = static_cast<std::uint32_t>(scopes.size());
        scopes.push_back(s);
        return result;
    }
    template <class... C>
    void flatten(const StaticView<C...>& v,
                 std::uint64_t offset,
                 std::int32_t priority,
                 std::uint32_t parent = STATIC_NONE) {
        const auto id = scope(v.options, offset, priority, parent);
        std::apply(
            [&](const auto&... child) {
                (mount(child, id), ...);
            },
            v.children);
    }
    template <class T>
    void mount(const StaticMount<T>& m, std::uint32_t parent) {
        flatten(m.value, m.offset, m.priority, parent);
    }
    void flatten(const StaticReserved& r,
                 std::uint64_t offset,
                 std::int32_t priority,
                 std::uint32_t parent) {
        scope({r.name, r.size, {}, AccessRouteKind::Direct, {}, {}, {}, {}, {}, {}},
              offset,
              priority,
              parent,
              false,
              true);
    }
    template <class T>
    void flatten(const StaticRepeatMount<T>& r,
                 std::uint64_t offset,
                 std::int32_t priority,
                 std::uint32_t parent) {
        const auto span = r.repeat.count * r.repeat.stride_bytes;
        const auto family =
            scope({r.name, span, {}, AccessRouteKind::Direct, {}, {}, {}, {}, {}, {}},
                  offset,
                  priority,
                  parent);
        std::size_t first = 0, first_size = 0;
        for (std::size_t i = 0; i < r.values.size(); ++i) {
            next_repeat = {true, r.repeat.count, r.repeat.stride_bytes, i};
            const auto before = scopes.size();
            flatten(r.values[i], i * r.repeat.stride_bytes, 0, family);
            if (scopes[before].size > r.repeat.stride_bytes)
                throw "static repeated view exceeds stride";
            if (!i) {
                first = before;
                first_size = scopes.size() - before;
            } else {
                if (scopes.size() - before != first_size)
                    throw "static repeated view geometry differs";
                for (std::size_t k = 0; k < first_size; ++k) {
                    const auto& a = scopes[first + k];
                    const auto& b = scopes[before + k];
                    if (a.name != b.name || a.size != b.size ||
                        a.base - scopes[first].base != b.base - scopes[before].base ||
                        a.priority != b.priority || a.domain != b.domain ||
                        a.resolver_type != b.resolver_type || a.pre_type != b.pre_type ||
                        a.route != b.route || a.policy.allow_read != b.policy.allow_read ||
                        a.policy.allow_write != b.policy.allow_write ||
                        a.policy.denied_read != b.policy.denied_read ||
                        a.policy.denied_write != b.policy.denied_write)
                        throw "static repeated view declarations differ";
                }
            }
        }
    }
    template <auto... M>
    void flatten(const StaticTarget<M...>& t,
                 std::uint64_t offset,
                 std::int32_t priority,
                 std::uint32_t parent) {
        using P = typename StaticTarget<M...>::Path;
        using B = typename StaticTarget<M...>::Value;
        static_assert(
            std::derived_from<B, Bundle>,
            "static target must name an entity bundle; put register slices in a separate entity");
        if (root_type != callback_type_name<typename P::Root>())
            throw "static target belongs to a different root type";
        unsigned selected = 0;
        (
            [&] {
                using V = typename StaticMemberPointer<decltype(M)>::Value;
                if constexpr (StaticRepeatType<V>::count) {
                    if (selected >= t.selected ||
                        t.selectors[selected] >= StaticRepeatType<V>::count)
                        throw "static target repeat selector out of range";
                    ++selected;
                }
            }(),
            ...);
        if (selected != t.selected)
            throw "unused static target selector";
        const auto id = scope({static_member_name<static_last_member<M...>()>(),
                               scopes[parent].size - offset,
                               {},
                               AccessRouteKind::Direct,
                               {},
                               {},
                               {},
                               {},
                               {},
                               {}},
                              offset,
                              priority,
                              parent,
                              true);
        scopes[id].bundle = &P::bundle;
        scopes[id].selectors = t.selectors;
        if constexpr (requires(const B& b) { b._regfw_schema_nodes(); }) {
            scopes[id].verify_schema = [](const Bundle* base) {
                const auto& b = *static_cast<const B*>(base);
                return b._regfw_schema_nodes() == Access::entity_nodes(b).size();
            };
        }
    }
};

struct RuntimeFormulaPlan {
    std::vector<StaticBinding> bindings;
    std::vector<StaticScope> scopes;
    std::vector<StaticIdentity> identities;
    std::vector<FormulaMountSpec> mounts;
    std::vector<FormulaArraySpec> arrays;
    std::vector<std::vector<ElementRecord>> sparse_tables;

    RuntimeFormulaPlan() = default;
    RuntimeFormulaPlan(RuntimeFormulaPlan&&) = default;
    RuntimeFormulaPlan& operator=(RuntimeFormulaPlan&&) = default;
    RuntimeFormulaPlan(const RuntimeFormulaPlan&) = delete;
    RuntimeFormulaPlan& operator=(const RuntimeFormulaPlan&) = delete;

    static RuntimeFormulaPlan build(std::vector<StaticScope> scopes, void* root);
    FormulaPlanView view() const noexcept {
        return {bindings, scopes, identities, mounts, arrays};
    }
};
template <class Root, auto Factory>
RuntimeFormulaPlan build_formula_layout_runtime(Root* root = nullptr) {
    StaticScopeFlattener f;
    f.root_type = callback_type_name<Root>();
    f.flatten(Factory(), 0, 0);
    if (root)
        return RuntimeFormulaPlan::build(std::move(f.scopes), root);
    RegisterMap tmp(UINT64_MAX & ~std::uint64_t{3}, "");
    Root prototype(reg::scope(tmp, 0, tmp.size_bytes(), ""));
    return RuntimeFormulaPlan::build(std::move(f.scopes), &prototype);
}
void install_formula_layout(RegisterMap&, void*, FormulaPlanView);
} // namespace detail
} // namespace reg

#define REGFW_DETAIL_LAYOUT_BACKEND(RegBundleType, ...)                                            \
    static const auto _regfw_plan =                                                                \
        ::reg::detail::build_formula_layout_runtime<RegBundleType, __VA_ARGS__>(this);             \
    ::reg::detail::install_formula_layout(_regfw_map, this, _regfw_plan.view())
#define REG_STATIC_LAYOUT(...)                                                                     \
    void configure_layout(::reg::RegisterMap& _regfw_map) {                                        \
        if (this->storage_only_scope() || region().base() != 0 ||                                  \
            region().size() != _regfw_map.size_bytes())                                            \
            throw ::reg::Error("REG_STATIC_LAYOUT belongs in the map's root bundle",               \
                               ::reg::ErrorKind::Configuration);                                   \
        REGFW_DETAIL_LAYOUT_BACKEND(RegBundleType, __VA_ARGS__);                                   \
    }

// Same composition vocabulary, selected explicitly within a compiled factory.
// Dynamic reg::view keeps its original return type and loop-assignment behavior.
namespace reg::compiled {
using namespace ::reg;
constexpr auto view(std::string_view name,
                    std::uint64_t size,
                    std::source_location at = std::source_location::current()) {
    return ::reg::static_view(name, size, at);
}
constexpr auto address_space(std::string_view name,
                             std::source_location at = std::source_location::current()) {
    return ::reg::static_address_space(name, at);
}
} // namespace reg::compiled
namespace reg::detail {
template <class Root, auto... M>
struct SymbolPath {
    using RootType = Root;
    template <auto Next>
    using Append = SymbolPath<Root, M..., Next>;
    static constexpr auto target(SymbolSelectors s)
        requires(sizeof...(M) > 0)
    {
        return StaticTarget<M...>{s.indices, s.count};
    }
};
template <bool Enable>
struct SymbolViewBuilder {};
template <>
struct SymbolViewBuilder<true> {
    constexpr auto view(std::string_view name,
                        std::uint64_t size,
                        std::source_location at = std::source_location::current()) const {
        return static_view(name, size, at);
    }
};
template <bool Enable>
struct SymbolSpaceBuilder {};
template <>
struct SymbolSpaceBuilder<true> {
    constexpr auto address_space(std::string_view name,
                                 std::source_location at = std::source_location::current()) const {
        return static_address_space(name, at);
    }
};
template <class B,
          class Path,
          class Sequence = std::make_index_sequence<automatic_member_count<B>()>>
struct SymbolObject;
template <class B, class Path, std::size_t... I>
    struct SymbolObject<B, Path, std::index_sequence<I...>> : SymbolViewBuilder < !requires {
    &B::view;
} >, SymbolSpaceBuilder<!requires { &B::address_space; }>,
    decltype(B::template _regfw_symbol_mixin<B, Path>(DeclarationIndex<I>{}))::type... {
    SymbolSelectors _regfw_selectors;
    constexpr explicit SymbolObject(SymbolSelectors s = {})
        : decltype(B::template _regfw_symbol_mixin<B, Path>(DeclarationIndex<I>{}))::type(s)...,
          _regfw_selectors(s) {
    }
    constexpr auto _regfw_target() const
        requires requires { Path::target(_regfw_selectors); }
    {
        return Path::target(_regfw_selectors);
    }
};
template <class B, class Path, std::size_t N>
struct SymbolArray {
    SymbolSelectors selectors;
    constexpr explicit SymbolArray(SymbolSelectors s) : selectors(s) {
    }
    constexpr auto operator[](std::size_t i) const {
        if (i >= N)
            throw "symbolic entity index out of range";
        auto s = selectors;
        if (s.count == MAX_REG_DIMS)
            throw "symbolic entity nesting exceeded";
        s.indices[s.count++] = static_cast<std::uint32_t>(i);
        return SymbolObject<B, Path>(s);
    }
    constexpr std::size_t size() const {
        return N;
    }
};
template <class Path, auto Member>
struct SymbolMemberValue {
    using V = typename StaticMemberPointer<decltype(Member)>::Value;
    using B = typename StaticRepeatType<V>::Value;
    using P = typename Path::template Append<Member>;
    static auto select() {
        if constexpr (StaticRepeatType<V>::count > 0)
            return std::type_identity<SymbolArray<B, P, StaticRepeatType<V>::count>>{};
        else
            return std::type_identity<SymbolObject<B, P>>{};
    }
    using type = typename decltype(select())::type;
};
template <class Root, class F>
struct SymbolFactory {
    constexpr auto operator()() const {
        return F{}(SymbolObject<Root, SymbolPath<Root>>{});
    }
};
template <class Root>
template <class F>
DeclaredLayoutRoot<Root>::DeclaredLayoutRoot(F&& factory) {
    using Factory = std::remove_cvref_t<F>;
    if constexpr (std::invocable<F&>)
        dynamic = LayoutRoot(std::forward<F>(factory));
    else {
        static_assert(std::is_empty_v<Factory> && std::is_default_constructible_v<Factory>,
                      "compiled REG_LAYOUT requires a capture-free [](auto layout) factory");
        // Built once by native C++ on first use; no complete consteval plan.
        install = [](RegisterMap& map, Root* root) {
            static const auto plan =
                build_formula_layout_runtime<Root, SymbolFactory<Root, Factory>{}>(root);
            install_formula_layout(map, root, plan.view());
        };
    }
}
template <class Root>
void apply_declared_layout(RegisterMap& map, Root* root, const DeclaredLayoutSpec<Root>& spec) {
    if (spec.root.install)
        spec.root.install(map, root);
    else
        apply_layout(map, LayoutSpec{spec.root.dynamic});
}
} // namespace reg::detail
