#!/usr/bin/env python3
"""Paired compile/RSS and runtime benchmark against the sync base branch."""
import argparse
import json
import os
import pathlib
import statistics
import subprocess
import threading
import time

def measured(cmd, cwd):
    started = time.monotonic()
    proc = subprocess.Popen(cmd, cwd=cwd, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, text=True)
    output = {}
    def drain(key, stream):
        output[key] = stream.read()
    threads = [
        threading.Thread(target=drain, args=("stdout", proc.stdout)),
        threading.Thread(target=drain, args=("stderr", proc.stderr)),
    ]
    for thread in threads:
        thread.start()
    _, status, usage = os.wait4(proc.pid, 0)
    for thread in threads:
        thread.join()
    code = os.waitstatus_to_exitcode(status)
    result = {
        "command": [str(x) for x in cmd],
        "exit_code": code,
        "wall_seconds": time.monotonic() - started,
        "peak_rss_kib": usage.ru_maxrss,
        "stdout": output.get("stdout", ""),
        "stderr": output.get("stderr", ""),
    }
    if code:
        raise RuntimeError(json.dumps(result, indent=2))
    return result

def run(cmd, cwd):
    p = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True)
    if p.returncode:
        raise RuntimeError(f"command failed: {cmd}\n{p.stdout}\n{p.stderr}")
    return p

def compile_flags(root, source, output, optimization):
    hlog_include = root / "third_party/hlog/include"
    return [
        "g++", "-std=c++20", optimization, "-g", "-fPIC",
        "-fno-strict-aliasing", "-I" + str(root / "include"),
        "-I" + str(hlog_include), "-c", str(source), "-o", str(output),
        "-ftime-report",
    ]

def build_runtime(root, source, out):
    run(["bash", "scripts/restore_hlog.sh"], root)
    build = out / "cmake-build"
    run([
        "cmake", "-S", str(root), "-B", str(build), "-G", "Ninja",
        "-DCMAKE_BUILD_TYPE=Release",
        "-DREGFW_BUILD_TESTS=OFF",
        "-DREGFW_BUILD_EXAMPLES=OFF",
    ], root)
    run(["cmake", "--build", str(build), "--target", "regfw", "--parallel", "2"], root)
    hlog_lib = root / "third_party/hlog/lib"
    exe = out / "bmu-template-runtime"
    cmd = [
        "g++", "-std=c++20", "-O3", "-DNDEBUG", "-fno-strict-aliasing",
        "-I" + str(root / "include"),
        "-I" + str(root / "third_party/hlog/include"),
        str(source), str(build / "libregfw.a"),
        "-L" + str(hlog_lib), "-Wl,-rpath," + str(hlog_lib),
        "-lhlog", "-pthread", "-o", str(exe),
    ]
    run(cmd, root)
    return exe

def parse_bench(text):
    fields = text.strip().split()
    if len(fields) != 6 or fields[0] != "BENCH":
        raise RuntimeError(f"unexpected benchmark output: {text!r}")
    return {
        "construct_ns": int(fields[1]),
        "finish_ns": int(fields[2]),
        "mmio_total_ns": int(fields[3]),
        "iterations": int(fields[4]),
        "checksum": int(fields[5]),
        "ns_per_mmio_transaction": int(fields[3]) / (2 * int(fields[4])),
    }

def main():
    p = argparse.ArgumentParser()
    p.add_argument("--base", required=True, type=pathlib.Path)
    p.add_argument("--candidate", required=True, type=pathlib.Path)
    p.add_argument("--source", required=True, type=pathlib.Path)
    p.add_argument("--out", required=True, type=pathlib.Path)
    p.add_argument("--iterations", type=int, default=1000000)
    p.add_argument("--runtime-repeats", type=int, default=3)
    p.add_argument("--optimization", choices=("O0", "O2"), default="O0")
    p.add_argument("--compile-only", action="store_true")
    a = p.parse_args()

    base = a.base.resolve()
    candidate = a.candidate.resolve()
    source = a.source.resolve()
    out = a.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    result = {
        "environment": {
            "platform": {key: getattr(os.uname(), key) for key in ("sysname", "nodename", "release", "version", "machine")},
            "cpu_affinity": sorted(os.sched_getaffinity(0)),
            "compiler": run(["g++", "--version"], candidate).stdout.splitlines()[0],
            "base": str(base),
            "candidate": str(candidate),
        },
        "compile": {},
        "runtime": {},
    }

    for label, root in (("base", base), ("candidate", candidate)):
        result["compile"][label] = {}
        for optimization in ("-" + a.optimization,):
            obj = out / f"{label}-{optimization[1:]}.o"
            r = measured(compile_flags(root, source, obj, optimization), root)
            (out / f"{label}-{optimization[1:]}.compile.log").write_text(
                r["stdout"] + r["stderr"], encoding="utf-8")
            result["compile"][label][optimization] = {
                "wall_seconds": r["wall_seconds"],
                "peak_rss_kib": r["peak_rss_kib"],
                "object_bytes": obj.stat().st_size,
            }

    # Persist compile measurements before the runtime phase so a runtime
    # fixture failure does not discard the compiler benchmark.
    (out / "results.json").write_text(json.dumps(result, indent=2) + "\n")

    if not a.compile_only:
        for label, root in (("base", base), ("candidate", candidate)):
            version_out = out / label
            version_out.mkdir()
            exe = build_runtime(root, source, version_out)
            cpu = min(os.sched_getaffinity(0))
            samples = []
            for _ in range(a.runtime_repeats):
                p_run = subprocess.run(
                    ["taskset", "-c", str(cpu), str(exe), str(a.iterations)],
                    cwd=version_out, text=True, capture_output=True)
                if p_run.returncode:
                    raise RuntimeError(p_run.stdout + p_run.stderr)
                samples.append(parse_bench(p_run.stdout))
            checksums = {s["checksum"] for s in samples}
            if len(checksums) != 1:
                raise RuntimeError(f"non-deterministic checksum for {label}: {checksums}")
            result["runtime"][label] = {
                "samples": samples,
                "median": {
                    key: statistics.median(s[key] for s in samples)
                    for key in ("construct_ns", "finish_ns", "mmio_total_ns",
                                "ns_per_mmio_transaction")
                },
                "checksum": samples[0]["checksum"],
            }

    (out / "results.json").write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result, indent=2))

if __name__ == "__main__":
    main()
