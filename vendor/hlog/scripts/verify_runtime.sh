#!/usr/bin/env bash
set -euo pipefail

LIB="${1:-}"
if [[ -z "${LIB}" ]]; then
    echo "usage: $0 /path/to/libhlog.so.1 or libhlog.1.dylib" >&2
    exit 2
fi

# Linux records a SONAME and lists dynamic symbols. macOS has neither readelf
# nor SONAME: otool reports the install name and nm lists defined externs.
if [[ "$(uname -s)" == "Darwin" ]]; then
    if command -v otool >/dev/null 2>&1; then
        otool -D "${LIB}" | grep -E 'libhlog\.1\.dylib$' >/dev/null || {
            echo "ERROR: expected install name libhlog.1.dylib" >&2
            exit 1
        }
    fi
    NM="nm -gU"
else
    if command -v readelf >/dev/null 2>&1; then
        readelf -d "${LIB}" | grep -E 'SONAME.*libhlog\.so\.1' >/dev/null || {
            echo "ERROR: expected SONAME libhlog.so.1" >&2
            exit 1
        }
    fi
    NM="nm -D --defined-only"
fi

# macOS symbols carry a leading underscore in the symbol table.
SYMBOLS="$(${NM} "${LIB}")"
for sym in \
    hlog_abi_version \
    hlog_init_default \
    hlog_init \
    hlog_load_level_config \
    hlog_set_level_rule \
    hlog_query_register \
    hlog_query_unregister \
    hlog_query_count \
    hlog_query_target_at \
    hlog_query_description_at \
    hlog_query_usage_at \
    hlog_query_execute \
    hlog_query_set_error \
    hlog_register_logger \
    hlog_enabled \
    hlog_write \
    hlog_hexdump \
    hlog_hexdump_ex \
    hlog_set_console_enabled \
    hlog_console_enabled \
    hlog_console_write \
    hlog_console_hexdump \
    hlog_console_hexdump_ex \
    hlog_set_module_level \
    hlog_flush; do
    echo "${SYMBOLS}" | grep -Eq "[[:space:]_]${sym}$" || {
        echo "ERROR: missing exported symbol ${sym}" >&2
        exit 1
    }
done

if ! command -v python3 >/dev/null 2>&1; then
    echo "python3 not found: skipped hlog ABI check: ${LIB}"
    exit 0
fi

abi="$({ python3 - "${LIB}" <<'PY'
import ctypes
import sys

runtime = ctypes.CDLL(sys.argv[1])
runtime.hlog_abi_version.restype = ctypes.c_uint32
print(runtime.hlog_abi_version())
PY
} 2>/dev/null)"
if [[ "${abi}" != "3" ]]; then
    echo "ERROR: expected hlog ABI 3, got ${abi:-unknown}" >&2
    exit 1
fi

echo "hlog runtime ABI v3 looks OK: ${LIB}"
