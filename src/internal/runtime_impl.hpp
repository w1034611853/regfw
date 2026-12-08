#pragma once
// Private implementation aggregation point. Not installed as a public header.
// The subheaders mirror the three layers of the runtime state:
//   EntityState -> bound AccessContext -> shared FormulaDecoder.
#include "formula_decoder.hpp"

namespace reg {
REGFW_DETAIL_ALWAYS_INLINE inline RegisterMap::IdentityCheck
RegisterMap::resolve_identity(const detail::IdentityWindow& window,
                              const IdentityResolveRequest& request,
                              AccessIdentity& identity) const {
    const auto* fn = window.resolver ? window.resolver->callback.get() : identity_resolver_.get();
    if (!fn)
        return IdentityCheck::Unbound;
    const auto result = (*fn)(request);
    if (result.value >= window.count)
        return result.error ? IdentityCheck::InvalidId : IdentityCheck::OutOfRange;
    identity = {window.domain,
                request.request_id,
                static_cast<std::uint32_t>(result.value),
                window.mode,
                request.source,
                window.trace_labels};
    return IdentityCheck::Ok;
}

template <class Context>
inline bool RegisterMap::pre(const Node& node,
                             const detail::ViewPreAccessChain* chain,
                             const Context& context) {
    const auto* fn = pre_access_.get();
    if (!fn && !chain)
        return true;
    auto invoke = [&](const PreFn& callback) {
        if constexpr (std::same_as<Context, RegAccessInfo>)
            callback(RegData{}, context);
        else
            callback.from_frame(0, context);
    };
    auto report = [&](std::string_view phase, const detail::AccessFailure* error = nullptr) {
        if constexpr (std::same_as<Context, RegAccessInfo>)
            log_error(phase, node.name, &context, error);
        else
            log_error(phase, node.name, context, error);
    };

    if (fn)
        try {
            invoke(*fn);
        } catch (...) {
            report("pre_access");
            return false;
        }
    if (chain)
        for (const auto& step : chain->steps) {
            const auto* callback = step.slot->callback.get();
            auto report_step = [&](const detail::AccessFailure* error = nullptr) {
                if (log_enabled(HLOG_LEVEL_ERROR))
                    report("view pre_access " + step.slot->name + " @ " + std::string(step.view),
                           error);
            };
            if (!callback) {
                const detail::AccessFailure error{
                    ErrorKind::Configuration, "view pre_access is not bound: ", step.slot->name};
                report_step(&error);
                return false;
            }
            try {
                invoke(*callback);
            } catch (...) {
                report_step();
                return false;
            }
        }
    return true;
}

REGFW_DETAIL_ALWAYS_INLINE inline HLogLevel
RegisterMap::access_log_level(const Node& n) const noexcept {
    if (!logger_ || n.log_policy == LogPolicy::Hidden)
        return HLOG_LEVEL_OFF;
    if (log_enabled(HLOG_LEVEL_TRACE))
        return HLOG_LEVEL_TRACE;
    if (n.log_policy == LogPolicy::Normal && log_enabled(HLOG_LEVEL_DEBUG))
        return HLOG_LEVEL_DEBUG;
    return HLOG_LEVEL_OFF;
}
} // namespace reg
