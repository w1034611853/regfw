#pragma once
// Bundle-level symbol metadata used by the optional compiled layout frontend.
// Register leaves never participate in templates, tuple schemas, or overloads.
namespace reg::detail {
template <auto Member>
inline constexpr unsigned char StaticMemberIdentity{};

template <auto... Members>
consteval bool static_unique_members() {
    constexpr std::array<const void*, sizeof...(Members)> identities{
        static_cast<const void*>(&StaticMemberIdentity<Members>)...};
    for (std::size_t i = 0; i < identities.size(); ++i)
        for (std::size_t j = i + 1; j < identities.size(); ++j)
            if (identities[i] == identities[j])
                return false;
    return true;
}

// Each child bundle probes only child bundles preceding it. No global counter,
// line number, friend injection, or runtime registration.
template <std::size_t I>
struct DeclarationIndex {};
template <std::size_t I, class F>
constexpr bool declaration_exists() {
    return requires(F f) { f(DeclarationIndex<I>{}); };
}
template <std::size_t Lo, std::size_t Hi, class F>
consteval std::size_t declaration_search() {
    if constexpr (Hi - Lo == 1)
        return Lo;
    else if constexpr (declaration_exists<(Lo + Hi) / 2, F>())
        return declaration_search<(Lo + Hi) / 2, Hi, F>();
    else
        return declaration_search<Lo, (Lo + Hi) / 2, F>();
}
template <class F, std::size_t Hi = 1>
consteval std::size_t declaration_count(F) {
    if constexpr (declaration_exists<Hi, F>())
        return declaration_count<F, Hi * 2>(F{});
    else
        return declaration_search<0, Hi, F>();
}
template <class B>
consteval std::size_t automatic_member_count() {
    return declaration_count([](auto i) -> decltype(B::_regfw_auto_probe(i)) {
        return {};
    });
}
struct SymbolSelectors {
    std::array<std::uint32_t, MAX_REG_DIMS> indices{};
    unsigned count{};
};
template <class Path, auto Member>
struct SymbolMemberValue;
template <class Path, auto Member>
using SymbolMemberValueT = typename SymbolMemberValue<Path, Member>::type;
} // namespace reg::detail

#define REGFW_DETAIL_AUTO_BUNDLE(NAME)                                                             \
    static constexpr auto _regfw_##NAME##_ordinal =                                                \
        ::reg::detail::declaration_count([](auto i) -> decltype(_regfw_auto_probe(i)) {            \
            return {};                                                                             \
        });                                                                                        \
    static auto _regfw_auto_probe(::reg::detail::DeclarationIndex<_regfw_##NAME##_ordinal + 1>)    \
        -> std::true_type;                                                                         \
    template <class RegfwOwner, class RegfwPath>                                                   \
    struct _regfw_##NAME##_symbol {                                                                \
        ::reg::detail::SymbolMemberValueT<RegfwPath, &RegfwOwner::NAME> NAME;                      \
        constexpr explicit _regfw_##NAME##_symbol(::reg::detail::SymbolSelectors s) : NAME(s) {    \
        }                                                                                          \
    };                                                                                             \
    template <class RegfwOwner, class RegfwPath>                                                   \
    static auto _regfw_symbol_mixin(::reg::detail::DeclarationIndex<_regfw_##NAME##_ordinal>)      \
        -> std::type_identity<_regfw_##NAME##_symbol<RegfwOwner, RegfwPath>>
