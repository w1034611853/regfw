#include "internal/runtime_impl.hpp"
#include <sstream>

namespace reg {
// Wide-register read/write and multi-beat transaction execution.
void RegisterMap::complete_read_event(Resolution& r, WideRegData value, bool source_ok) {
    if (!source_ok)
        return;
    auto& n = *r.entry.node;
    if (n.is_wide()) {
        const auto* callback = n.wide->wide_read_complete_callback.get();
        if (callback)
            try {
                (*callback)(value, r.info);
            } catch (...) {
                log_error("on_read_complete", n.name, &r.info);
            }
    } else {
        const auto* callback = n.read_complete_callback.get();
        if (callback)
            try {
                (*callback)(value.low_u64(), r.info);
            } catch (...) {
                log_error("on_read_complete", n.name, &r.info);
            }
    }
}

detail::AccessFailure RegisterMap::refresh_wide(Resolution& r, WideAccessValues& values) {
    auto& i = r.info;
    auto& n = *r.entry.node;
    values.raw_data = WideRegData(i.raw_data);
    values.bus_mask = WideRegData(detail::low_mask(i.size * 8)) << (i.internal_byte_offset * 8);
    values.bus_data = values.raw_data << (i.internal_byte_offset * 8);
    if (auto error = detail::invoke_access_user([&] {
            values.stored_before = values.stored_after = n.read_wide(r.entry.linear);
        }))
        return error;
    i.stored_before = i.stored_after = values.stored_before.low_u64();
    i.wide_values = &values;
    return {};
}

RegMmioWriteResult RegisterMap::write_wide(Resolution& r, RegData request_value) {
    auto& n = *r.entry.node;
    auto& i = r.info;
    const auto failed = [&](const detail::AccessFailure& error) {
        return RegMmioWriteResult{request_error(i.kind, i.address, request_value, i.size, error)};
    };
    WideAccessValues values;
    if (!n.derivations.empty() || log_enabled(HLOG_LEVEL_ERROR))
        if (auto error = refresh_wide(r, values))
            return failed(error);
    if (auto error = prepare(r))
        return {*error};
    if (auto error = refresh_wide(r, values))
        return failed(error);
    if (!pre(r))
        return {RegMemTxResult::Ignored};
    WideRegData old, after;
    if (auto error = detail::invoke_access_user([&] {
            old = n.read_wide(r.entry.linear);
            const auto mask = values.bus_mask & n.wide->wide_writable_mask;
            const auto result =
                n.apply_wide_write(old, (old & ~values.bus_mask) | values.bus_data, mask);
            after = ((old & ~mask) | (result & mask)) & n.wide_mask();
            n.write_wide(r.entry.linear, after);
        }))
        return failed(error);
    values.stored_before = old;
    values.stored_after = after;
    i.stored_before = old.low_u64();
    i.stored_after = after.low_u64();
    access_log(r, i.stored_after);
    const auto* callback = n.wide->wide_write_callback.get();
    if (callback)
        try {
            (*callback)(old, i);
        } catch (...) {
            log_error("on_write", n.name, &i);
        }
    return {};
}

RegMmioReadResult RegisterMap::read_wide(Resolution& r) {
    auto& n = *r.entry.node;
    auto& i = r.info;
    const auto failed = [&](const detail::AccessFailure& error) {
        return RegMmioReadResult{INVALID_READ_VALUE & detail::low_mask(i.size * 8),
                                 request_error(i.kind, i.address, 0, i.size, error)};
    };
    WideAccessValues values;
    if (!n.derivations.empty() || log_enabled(HLOG_LEVEL_ERROR))
        if (auto error = refresh_wide(r, values))
            return failed(error);
    if (auto error = prepare(r))
        return {INVALID_READ_VALUE & detail::low_mask(i.size * 8), *error};
    if (auto error = refresh_wide(r, values))
        return failed(error);
    if (!pre(r))
        return {REG_READ_CALLBACK_ERROR_MAGIC & detail::low_mask(i.size * 8)};
    WideRegData before, after, returned;
    if (auto error = detail::invoke_access_user([&] {
            before = after = n.read_wide(r.entry.linear);
            returned = n.apply_wide_read(after, values.bus_mask) & n.wide_mask();
            after &= n.wide_mask();
            n.write_wide(r.entry.linear, after);
        }))
        return failed(error);
    values.stored_before = before;
    values.stored_after = after;
    i.stored_before = before.low_u64();
    i.stored_after = after.low_u64();
    const auto* callback = n.wide->wide_read_callback.get();
    bool source_ok = true;
    if (callback)
        try {
            returned = (*callback)(returned, i) & n.wide_mask();
        } catch (...) {
            log_error("on_read", n.name, &i);
            source_ok = false;
            returned = WideRegData(REG_READ_CALLBACK_ERROR_MAGIC);
        }
    auto lane = (returned >> (i.internal_byte_offset * 8)).low_u64() & detail::low_mask(i.size * 8);
    access_log(r, lane);
    complete_read_event(r, returned, source_ok);
    return {lane};
}

WideRegData RegisterMap::read_storage(const Node& n, std::size_t index) const {
    return n.is_wide() ? n.read_wide(index) : WideRegData(n.read_scalar(index));
}

void RegisterMap::write_storage(Node& n, std::size_t index, WideRegData value) {
    value &= WideRegData::mask(n.value_size * 8);
    if (n.is_wide())
        n.write_wide(index, value);
    else
        n.write_scalar(index, value.low_u64());
}

detail::AccessFailure RegisterMap::transaction_values(Resolution& r, WideAccessValues& values) {
    auto& i = r.info;
    auto& n = *r.entry.node;
    values.raw_data = WideRegData(i.raw_data);
    values.bus_mask = WideRegData(detail::low_mask(i.size * 8)) << (i.internal_byte_offset * 8);
    values.bus_data = values.raw_data << (i.internal_byte_offset * 8);
    if (auto error = detail::invoke_access_user([&] {
            values.stored_before = values.stored_after = read_storage(n, r.entry.linear);
        }))
        return error;
    if (n.is_wide())
        i.wide_values = &values;
    i.stored_before = i.stored_after = values.stored_before.low_u64();
    return {};
}

RegMmioWriteResult RegisterMap::write_transaction(Resolution& r, RegData request_value) {
    auto& n = *r.entry.node;
    auto& i = r.info;
    const auto failed = [&](const detail::AccessFailure& error) {
        return RegMmioWriteResult{request_error(i.kind, i.address, request_value, i.size, error)};
    };
    WideAccessValues values;
    if (!n.derivations.empty() || log_enabled(HLOG_LEVEL_ERROR))
        if (auto error = transaction_values(r, values))
            return failed(error);
    if (auto error = prepare(r))
        return {*error};
    if (auto error = transaction_values(r, values))
        return failed(error);
    if (!pre(r))
        return {RegMemTxResult::Ignored};
    auto& state = n.transaction_state[r.entry.linear];
    auto policy = n.transaction_policy.write;
    bool complete = policy == SplitWriteMode::CommitOnHigh
                        ? unsigned(i.internal_byte_offset) + i.size == n.value_size
                        : i.internal_byte_offset == 0;
    auto pending = (state.write_pending & ~values.bus_mask) | values.bus_data,
         mask = state.write_mask | values.bus_mask;
    if (!complete) {
        state.write_pending = pending;
        state.write_mask = mask;
        access_log(r, i.raw_data, "stage-write");
        return {};
    }
    values.bus_data = pending;
    values.bus_mask = mask;
    i.bus_data = pending.low_u64();
    i.bus_mask = mask.low_u64();
    auto effective =
        mask & (n.is_wide() ? n.wide->wide_writable_mask : WideRegData(n.writable_mask));
    WideRegData old, after;
    if (auto error = detail::invoke_access_user([&] {
            old = read_storage(n, r.entry.linear);
            const auto merged = (old & ~mask) | pending;
            const auto result = n.is_wide()
                                    ? n.apply_wide_write(old, merged, effective)
                                    : WideRegData(n.apply_write(
                                          old.low_u64(), merged.low_u64(), effective.low_u64()));
            write_storage(n, r.entry.linear, (old & ~effective) | (result & effective));
            after = read_storage(n, r.entry.linear);
        }))
        return failed(error);
    state.write_pending = {};
    state.write_mask = {};
    values.stored_before = old;
    values.stored_after = after;
    i.stored_before = old.low_u64();
    i.stored_after = after.low_u64();
    access_log(r, i.stored_after, "commit-write");
    if (n.is_wide()) {
        const auto* callback = n.wide->wide_write_callback.get();
        if (callback)
            try {
                (*callback)(old, i);
            } catch (...) {
                log_error("on_write", n.name, &i);
            }
    } else {
        const auto* callback = n.write_callback.get();
        if (callback)
            try {
                (*callback)(old.low_u64(), i);
            } catch (...) {
                log_error("on_write", n.name, &i);
            }
    }
    return {};
}

RegMmioReadResult RegisterMap::read_transaction(Resolution& r) {
    auto& n = *r.entry.node;
    auto& i = r.info;
    const auto failed = [&](const detail::AccessFailure& error) {
        return RegMmioReadResult{INVALID_READ_VALUE & detail::low_mask(i.size * 8),
                                 request_error(i.kind, i.address, 0, i.size, error)};
    };
    WideAccessValues values;
    if (!n.derivations.empty() || log_enabled(HLOG_LEVEL_ERROR))
        if (auto error = transaction_values(r, values))
            return failed(error);
    if (auto error = prepare(r))
        return {INVALID_READ_VALUE & detail::low_mask(i.size * 8), *error};
    if (auto error = transaction_values(r, values))
        return failed(error);
    if (!pre(r))
        return {REG_READ_CALLBACK_ERROR_MAGIC & detail::low_mask(i.size * 8)};
    auto& state = n.transaction_state[r.entry.linear];
    auto policy = n.transaction_policy.read;
    bool start = policy == SplitReadMode::SnapshotOnLow
                     ? i.internal_byte_offset == 0
                     : unsigned(i.internal_byte_offset) + i.size == n.value_size;
    bool complete = policy == SplitReadMode::SnapshotOnLow
                        ? unsigned(i.internal_byte_offset) + i.size == n.value_size
                        : i.internal_byte_offset == 0;
    if (!start && !state.has_read_snapshot) {
        if (log_enabled(HLOG_LEVEL_WARN)) {
            const auto expected =
                policy == SplitReadMode::SnapshotOnLow ? 0 : n.value_size - i.size;
            std::ostringstream reason;
            reason << "read-without-start: register=" << n.name << " width=" << n.value_size * 8
                   << " bits; received byte offset=" << unsigned(i.internal_byte_offset)
                   << " size=" << unsigned(i.size)
                   << "; required first beat byte offset=" << expected << " ("
                   << (policy == SplitReadMode::SnapshotOnLow ? "LOW_TO_HIGH" : "HIGH_TO_LOW")
                   << "); no active read snapshot";
            const auto message = reason.str();
            emit_log({HLOG_LEVEL_WARN, "read-without-start", n.name, &i, 0, {}, message});
        }
        return {INVALID_READ_VALUE & detail::low_mask(i.size * 8), RegMemTxResult::Unsupported};
    }
    WideRegData returned;
    if (start) {
        state.has_read_snapshot = false;
        WideRegData before, after;
        auto all = WideRegData::mask(n.value_size * 8);
        if (auto error = detail::invoke_access_user([&] {
                before = after = read_storage(n, r.entry.linear);
                if (n.is_wide())
                    returned = n.apply_wide_read(after, all) & all;
                else {
                    auto scalar = after.low_u64();
                    returned = WideRegData(n.apply_read(scalar, all.low_u64()));
                    after = WideRegData(scalar);
                }
                write_storage(n, r.entry.linear, after);
                after = read_storage(n, r.entry.linear);
            }))
            return failed(error);
        values.stored_before = before;
        values.stored_after = after;
        i.stored_before = before.low_u64();
        i.stored_after = after.low_u64();
        bool callback_failed = false;
        if (n.is_wide()) {
            const auto* callback = n.wide->wide_read_callback.get();
            if (callback)
                try {
                    returned = (*callback)(returned, i) & all;
                } catch (...) {
                    log_error("on_read", n.name, &i);
                    callback_failed = true;
                }
        } else {
            const auto* callback = n.read_callback.get();
            if (callback)
                try {
                    returned = WideRegData((*callback)(returned.low_u64(), i)) & all;
                } catch (...) {
                    log_error("on_read", n.name, &i);
                    callback_failed = true;
                }
        }
        if (callback_failed)
            returned = WideRegData(REG_READ_CALLBACK_ERROR_MAGIC);
        state.read_snapshot = returned;
        state.has_read_snapshot = !complete;
        state.read_source_ok = !callback_failed;
    } else {
        returned = state.read_snapshot;
        if (complete)
            state.has_read_snapshot = false;
    }
    auto lane = (returned >> (i.internal_byte_offset * 8)).low_u64() & detail::low_mask(i.size * 8);
    access_log(r, lane, start ? "snapshot-read" : complete ? "complete-read" : "snapshot-lane");
    if (complete)
        complete_read_event(r, returned, state.read_source_ok);
    return {lane};
}
} // namespace reg
