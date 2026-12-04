import csv
from pathlib import Path
import os
import random
import statistics
import subprocess
import sys


root = Path.cwd()
modes = (
    'hot-read',
    'random-read',
    'random-write',
    'alias-read',
    'callback-read',
    'callback-info-read',
    'byte-read',
    'info-logger-read',
    'large-read',
    'vf-remap-read',
)
sync = '--sync' in sys.argv
rounds = 9
if '--callback-options' in sys.argv:
    modes += ('callback-frozen-read', 'callback-frozen-info-read', 'callback-value-read', 'callback-scalar-read')
allowed = sorted(os.sched_getaffinity(0))
cpu = allowed[min(4, len(allowed) - 1)]
os.sched_setaffinity(0, {cpu})
print(f'Fixed CPU: {cpu}; rounds: {rounds}; timed operations per run: 2,097,152', flush=True)

records = []
for round_index in range(rounds):
    order = list(modes)
    random.Random(2026 + round_index).shuffle(order)
    for mode in order:
        implementations = ['rust', 'cpp-view']
        if mode.startswith('callback-frozen-') or mode in ('callback-value-read', 'callback-scalar-read'):
            implementations = ['rust']
        elif mode != 'vf-remap-read' and not (sync and mode == 'alias-read'):
            implementations.insert(1, 'cpp')
        rotation = round_index % len(implementations)
        implementations = implementations[rotation:] + implementations[:rotation]
        checksums = []
        for implementation in implementations:
            command = [root / f'bench-{implementation}', mode]
            if implementation == 'cpp-view':
                command = [root / 'bench-cpp', mode, 'view']
            line = subprocess.check_output(command, text=True).split()
            case, ns, setup_ns, checksum = line[:4]
            if case != mode:
                raise ValueError(f'Unexpected output {line!r}')
            records.append((round_index + 1, mode, implementation, float(ns), int(setup_ns), checksum))
            checksums.append(checksum)
        if len(set(checksums)) != 1:
            raise ValueError(f'Semantic mismatch for {mode}: {checksums}')

with (root / 'mmio-results.csv').open('w', newline='') as stream:
    writer = csv.writer(stream)
    writer.writerow(('round', 'case', 'implementation', 'ns_per_op', 'setup_ns', 'checksum'))
    writer.writerows(records)

for mode in modes:
    for implementation in ('rust', 'cpp', 'cpp-view'):
        selected = [row for row in records if row[1:3] == (mode, implementation)]
        if not selected:
            continue
        times = [row[3] for row in selected]
        setup = statistics.median(row[4] for row in selected) / 1000
        print(
            f'{mode:15} {implementation:8} '
            f'{statistics.median(times):7.2f} ns/op '
            f'[{min(times):.2f}, {max(times):.2f}] '
            f'setup {setup:.2f} us',
        )
