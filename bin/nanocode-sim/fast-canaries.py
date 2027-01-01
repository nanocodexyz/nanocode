#!/usr/bin/env python3
"""Fast mutation-canary runner for all canary rows in bin/nanocode-sim/cfo.sh."""

from __future__ import annotations

import argparse
import concurrent.futures
import dataclasses
import heapq
import math
import os
import re
import select
import shlex
import signal
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
DEFAULT_CFO = HERE / "cfo.sh"
DEFAULT_SEEDS_FILE = HERE / "canary-seeds.txt"
DEFAULT_BIN = "./target/release/nanocode-sim"
DEFAULT_CANARY_SEEDS = 400
DEFAULT_TIMEOUT_SECS = 300.0
SINGLE_RUN_SCENARIOS = frozenset({"shell_stop", "shell_memory"})

BUILTIN_MS: dict[str, float] = {
    "board": 260.0,
    "request_close": 95.0,
    "executor": 90.0,
    "host_interrupt": 65.0,
    "steer_carry": 55.0,
    "antigravity_durable": 50.0,
    "cell_calls": 45.0,
    "runtime": 30.0,
    "inbox_stress": 25.0,
    "cross_provider_parity": 20.0,
    "cold_resume_wire": 20.0,
    "wire_parity": 15.0,
    "audit_parity": 15.0,
    "agents": 9.0,
    "long_thread": 9.0,
    "alloc": 9.0,
    "board_sync": 9.0,
}
DEFAULT_MS = 4.0
MUTATION_CAUGHT_RE = re.compile(r"^MUTATION\s+\S+\s+caught by\s+(\d+)\s+seeds", re.MULTILINE)
SEED_LINE_RE = re.compile(r"^SEED seed=(\d+) (pass|fail)$")


@dataclasses.dataclass(frozen=True)
class CanaryRow:
    index: int
    line_no: int
    weight: int
    name: str
    kind_raw: str
    seeds: int
    floor: int
    unit_seeds: int | None
    unit_secs: int | None
    scenario: str
    flags: tuple[str, ...]


@dataclasses.dataclass(frozen=True)
class CachedSeed:
    seed: int
    duration_ms: float


@dataclasses.dataclass(frozen=True)
class CanaryResult:
    row: CanaryRow
    caught: bool
    seed: int | None
    duration_s: float
    single_seed_ms: float | None
    mode: str
    fallback: bool
    reason: str
    replay: str


def parse_cfo_canaries(cfo_path: Path) -> list[CanaryRow]:
    text = cfo_path.read_text(encoding="utf-8")
    marker = "\ndefault_table='\n"
    if marker not in text:
        raise ValueError(f"{cfo_path}: missing default_table block")
    before, rest = text.split(marker, 1)
    if "\n'\n" not in rest:
        raise ValueError(f"{cfo_path}: unterminated default_table block")
    table_body = rest.split("\n'\n", 1)[0]
    table_start_line = before.count("\n") + 2

    rows: list[CanaryRow] = []
    for offset, raw in enumerate(table_body.splitlines()):
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        fields = shlex.split(stripped)
        if len(fields) < 4:
            raise ValueError(f"{cfo_path}:{table_start_line + offset}: malformed table row: {raw!r}")
        weight_s, name, kind_raw = fields[0], fields[1], fields[2]
        flags = tuple(fields[3:])
        parts = kind_raw.split(":")
        if parts[0] != "canary":
            continue
        weight = int(weight_s)
        seeds = int(parts[1]) if len(parts) >= 2 else DEFAULT_CANARY_SEEDS
        floor = int(parts[2]) if len(parts) >= 3 else 1
        unit_seeds = int(parts[3]) if len(parts) >= 4 else None
        unit_secs = int(parts[4]) if len(parts) >= 5 else None
        if seeds <= 0:
            raise ValueError(f"{cfo_path}:{table_start_line + offset}: invalid seed count in {kind_raw!r}")
        scenario = "unknown"
        for i in range(len(flags) - 1):
            if flags[i] == "--scenario":
                scenario = flags[i + 1]
        rows.append(
            CanaryRow(
                index=len(rows),
                line_no=table_start_line + offset,
                weight=weight,
                name=name,
                kind_raw=kind_raw,
                seeds=seeds,
                floor=floor,
                unit_seeds=unit_seeds,
                unit_secs=unit_secs,
                scenario=scenario,
                flags=flags,
            )
        )
    return rows


def load_cached_seeds(path: Path) -> dict[str, CachedSeed]:
    cached: dict[str, CachedSeed] = {}
    if not path.is_file():
        return cached
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split()
        if len(parts) < 2:
            continue
        name = parts[0]
        try:
            seed = int(parts[1])
            dur_ms = float(parts[2]) if len(parts) >= 3 else 0.0
        except ValueError:
            continue
        cached[name] = CachedSeed(seed=seed, duration_ms=dur_ms)
    return cached


def save_cached_seeds(path: Path, entries: dict[str, CachedSeed]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + f".tmp.{os.getpid()}")
    lines = ["# canary-seeds.txt: <name> <seed> <duration_ms>"]
    for name in sorted(entries):
        entry = entries[name]
        lines.append(f"{name} {entry.seed} {entry.duration_ms:.2f}")
    tmp.write_text("\n".join(lines) + "\n", encoding="utf-8")
    os.replace(tmp, path)


def parse_shard(spec: str) -> tuple[int, int]:
    m = re.fullmatch(r"(\d+)/(\d+)", spec.strip())
    if not m:
        raise argparse.ArgumentTypeError("--shard expects 0-based IDX/TOT (e.g. 0/4 .. 3/4)")
    idx, tot = int(m.group(1)), int(m.group(2))
    if tot <= 0 or not (0 <= idx < tot):
        raise argparse.ArgumentTypeError(
            f"--shard {spec!r} out of range: expects 0-based IDX/TOT with 0 <= IDX < TOT (e.g. 0/{max(tot, 1)} .. {max(tot - 1, 0)}/{max(tot, 1)})"
        )
    return idx, tot


def estimate_ms(row: CanaryRow, cached: dict[str, CachedSeed], discover: bool) -> float:
    base = BUILTIN_MS.get(row.scenario, DEFAULT_MS)
    entry = cached.get(row.name)
    if entry is not None and entry.duration_ms > 0.0:
        if discover:
            return entry.duration_ms * (1.0 + 0.25 * math.sqrt(row.seeds))
        return entry.duration_ms
    if discover:
        return base * (1.0 + math.sqrt(row.seeds))
    return base * (1.0 + 0.5 * math.sqrt(row.seeds))


def lpt_shard(
    rows: list[CanaryRow],
    shard: tuple[int, int],
    cached: dict[str, CachedSeed],
    discover: bool,
) -> tuple[list[CanaryRow], list[float]]:
    idx, tot = shard
    weighted = [(estimate_ms(row, cached, discover), row) for row in rows]
    weighted.sort(key=lambda item: (-item[0], item[1].index))
    if tot == 1:
        total_est = sum(w for w, _ in weighted)
        return [row for _, row in weighted], [total_est]

    heap: list[tuple[float, int]] = [(0.0, s) for s in range(tot)]
    heapq.heapify(heap)
    buckets: list[list[CanaryRow]] = [[] for _ in range(tot)]
    loads = [0.0 for _ in range(tot)]
    for weight, row in weighted:
        load, s = heapq.heappop(heap)
        buckets[s].append(row)
        new_load = load + weight
        loads[s] = new_load
        heapq.heappush(heap, (new_load, s))
    return buckets[idx], loads


def resolve_binary(bin_arg: str, explicit: bool) -> Path:
    candidates = [Path(bin_arg)]
    if not explicit:
        repo_bin = HERE.parent.parent / "target" / "release" / "nanocode-sim"
        if repo_bin not in candidates:
            candidates.append(repo_bin)
    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand.resolve()
    tried = ", ".join(str(c) for c in candidates)
    raise FileNotFoundError(f"nanocode-sim binary not found or not executable (tried: {tried})")


def detect_stop_after(binary: Path) -> bool:
    try:
        proc = subprocess.run(
            [str(binary)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=10.0,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return False
    return "--stop-after" in (proc.stdout + proc.stderr)


def sanitize_flags(row: CanaryRow) -> list[str]:
    flags: list[str] = []
    skip_next = False
    for flag in row.flags:
        if skip_next:
            skip_next = False
            continue
        if flag == "--jobs":
            skip_next = True
            continue
        flags.append(flag)
    if row.scenario == "host_interrupt":
        flags.extend(["--jobs", "1"])
    return flags


def is_caught(rc: int, output: str) -> bool:
    if rc != 0:
        return False
    match = MUTATION_CAUGHT_RE.search(output)
    return match is not None and int(match.group(1)) > 0


def summarize_failure(rc: int, output: str, timed_out: bool, timeout_s: float) -> str:
    if timed_out:
        return f"timeout after {timeout_s:.1f}s"
    if rc < 0:
        try:
            sig_name = signal.Signals(-rc).name
        except ValueError:
            sig_name = f"SIG{-rc}"
        return f"killed by {sig_name}"
    for line in output.splitlines():
        if line.startswith(("MUTATION ", "FAIL ", "error:")) or "panicked" in line:
            return f"exit {rc}: {line[:200]}"
    tail = [line for line in output.splitlines() if line.strip()][-2:]
    return f"exit {rc}: {' | '.join(tail)[:200]}" if tail else f"exit {rc}"


def run_sim_command(
    cmd: list[str],
    timeout_s: float,
    parse_seed_lines: bool = False,
) -> tuple[int, str, float, bool, int | None, float | None]:
    t0 = time.monotonic()
    last_seed_t = t0
    caught_seed: int | None = None
    caught_seed_ms: float | None = None

    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    assert proc.stdout is not None
    fd = proc.stdout.fileno()
    buf = b""
    chunks: list[bytes] = []
    timed_out = False
    deadline = t0 + timeout_s

    try:
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                timed_out = True
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                break
            ready, _, _ = select.select([fd], [], [], remaining)
            if not ready:
                timed_out = True
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                break
            data = os.read(fd, 65536)
            if not data:
                break
            now = time.monotonic()
            chunks.append(data)
            if parse_seed_lines:
                buf += data
                *lines, buf = buf.split(b"\n")
                for raw_line in lines:
                    decoded = raw_line.decode("utf-8", errors="replace")
                    m = SEED_LINE_RE.match(decoded)
                    if m:
                        seed_val = int(m.group(1))
                        verdict = m.group(2)
                        seed_ms = (now - last_seed_t) * 1000.0
                        last_seed_t = now
                        if verdict == "fail" and caught_seed is None:
                            caught_seed = seed_val
                            caught_seed_ms = seed_ms
        rc = proc.wait()
    finally:
        proc.stdout.close()

    elapsed = time.monotonic() - t0
    output = b"".join(chunks).decode("utf-8", errors="replace")
    if parse_seed_lines and buf and caught_seed is None:
        m = SEED_LINE_RE.match(buf.decode("utf-8", errors="replace"))
        if m and m.group(2) == "fail":
            caught_seed = int(m.group(1))
            caught_seed_ms = (time.monotonic() - last_seed_t) * 1000.0
    return rc, output, elapsed, timed_out, caught_seed, caught_seed_ms


def escalating_windows(total_seeds: int) -> list[tuple[int, int]]:
    bounds = [1, 8, 32, 128]
    windows: list[tuple[int, int]] = []
    start = 0
    for end in bounds:
        if start >= total_seeds:
            break
        hi = min(end, total_seeds)
        if hi > start:
            windows.append((start, hi))
            start = hi
    step = 256
    while start < total_seeds:
        hi = min(start + step, total_seeds)
        windows.append((start, hi))
        start = hi
    return windows


def run_full_window(
    binary: Path,
    row: CanaryRow,
    flags: list[str],
    timeout_s: float,
    supports_stop_after: bool,
) -> tuple[bool, int | None, float, float | None, str, str]:
    eff_timeout = max(timeout_s, float(row.unit_secs or 0))
    if row.scenario in SINGLE_RUN_SCENARIOS:
        cmd = [str(binary), "--seed", "0", *flags]
        rc, out, elapsed, timed_out, _, _ = run_sim_command(cmd, eff_timeout, parse_seed_lines=False)
        if not timed_out and is_caught(rc, out):
            return True, 0, elapsed, elapsed * 1000.0, "", " ".join(shlex.quote(c) for c in cmd)
        reason = summarize_failure(rc, out, timed_out, eff_timeout)
        return False, None, elapsed, None, reason, " ".join(shlex.quote(c) for c in cmd)

    if supports_stop_after:
        cmd = [
            str(binary),
            "--seeds",
            f"0..{row.seeds}",
            "--seed-lines",
            "--stop-after",
            "1",
            *flags,
        ]
        rc, out, elapsed, timed_out, caught_seed, seed_ms = run_sim_command(
            cmd, eff_timeout, parse_seed_lines=True
        )
        replay = " ".join(shlex.quote(c) for c in [str(binary), "--seeds", f"0..{row.seeds}", *flags])
        if not timed_out and is_caught(rc, out):
            seed_found = caught_seed if caught_seed is not None else 0
            single_ms = seed_ms if seed_ms is not None else elapsed * 1000.0
            return True, seed_found, elapsed, single_ms, "", replay
        reason = summarize_failure(rc, out, timed_out, eff_timeout)
        return False, None, elapsed, None, reason, replay

    total_elapsed = 0.0
    last_reason = "not caught"
    replay = " ".join(shlex.quote(c) for c in [str(binary), "--seeds", f"0..{row.seeds}", *flags])
    for lo, hi in escalating_windows(row.seeds):
        cmd = [str(binary), "--seeds", f"{lo}..{hi}", "--seed-lines", *flags]
        rc, out, elapsed, timed_out, caught_seed, seed_ms = run_sim_command(
            cmd, eff_timeout, parse_seed_lines=True
        )
        total_elapsed += elapsed
        if not timed_out and is_caught(rc, out):
            seed_found = caught_seed if caught_seed is not None else lo
            single_ms = seed_ms if seed_ms is not None else elapsed * 1000.0
            return True, seed_found, total_elapsed, single_ms, "", replay
        last_reason = summarize_failure(rc, out, timed_out, eff_timeout)
        if timed_out or rc < 0:
            break
    return False, None, total_elapsed, None, last_reason, replay


def execute_canary(
    binary: Path,
    row: CanaryRow,
    cached: CachedSeed | None,
    discover: bool,
    timeout_s: float,
    supports_stop_after: bool,
) -> CanaryResult:
    flags = sanitize_flags(row)
    eff_timeout = max(timeout_s, float(row.unit_secs or 0))

    if discover:
        caught, seed, elapsed, seed_ms, reason, replay = run_full_window(
            binary, row, flags, eff_timeout, supports_stop_after
        )
        return CanaryResult(
            row=row,
            caught=caught,
            seed=seed,
            duration_s=elapsed,
            single_seed_ms=seed_ms,
            mode="discover",
            fallback=False,
            reason=reason,
            replay=replay,
        )

    if cached is not None and (
        row.scenario in SINGLE_RUN_SCENARIOS or 0 <= cached.seed < row.seeds
    ):
        cmd = [str(binary), "--seed", str(cached.seed), *flags]
        rc, out, elapsed, timed_out, _, _ = run_sim_command(cmd, eff_timeout, parse_seed_lines=False)
        if not timed_out and is_caught(rc, out):
            return CanaryResult(
                row=row,
                caught=True,
                seed=cached.seed,
                duration_s=elapsed,
                single_seed_ms=elapsed * 1000.0,
                mode="cached",
                fallback=False,
                reason="",
                replay=" ".join(shlex.quote(c) for c in cmd),
            )
        caught, seed, fb_elapsed, seed_ms, reason, replay = run_full_window(
            binary, row, flags, eff_timeout, supports_stop_after
        )
        return CanaryResult(
            row=row,
            caught=caught,
            seed=seed,
            duration_s=elapsed + fb_elapsed,
            single_seed_ms=seed_ms,
            mode="fallback",
            fallback=True,
            reason=reason,
            replay=replay,
        )

    caught, seed, elapsed, seed_ms, reason, replay = run_full_window(
        binary, row, flags, eff_timeout, supports_stop_after
    )
    return CanaryResult(
        row=row,
        caught=caught,
        seed=seed,
        duration_s=elapsed,
        single_seed_ms=seed_ms,
        mode="full",
        fallback=True,
        reason=reason,
        replay=replay,
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="fast-canaries.py",
        description=(
            "Fast mutation-canary runner for every canary row in bin/nanocode-sim/cfo.sh. "
            "Runs each canary on its cached fastest catching seed from canary-seeds.txt with "
            "automatic fallback to the full cfo.sh seed window, or discovers catching seeds with --discover."
        ),
    )
    parser.add_argument(
        "--bin",
        dest="binary",
        default=None,
        help=f"Path to nanocode-sim binary (default: {DEFAULT_BIN})",
    )
    parser.add_argument(
        "-j",
        "--jobs",
        type=int,
        default=os.cpu_count() or 1,
        help="Concurrent worker processes (default: os.cpu_count())",
    )
    parser.add_argument(
        "--shard",
        type=parse_shard,
        default=(0, 1),
        metavar="IDX/TOT",
        help="0-based horizontal shard IDX/TOT with 0 <= IDX < TOT (LPT-balanced by duration/seed, default: 0/1)",
    )
    parser.add_argument(
        "--discover",
        action="store_true",
        help="Discover fastest catching seed for each canary and write bin/nanocode-sim/canary-seeds.txt",
    )
    parser.add_argument(
        "--cfo",
        type=Path,
        default=DEFAULT_CFO,
        help=f"Path to cfo.sh table (default: {DEFAULT_CFO})",
    )
    parser.add_argument(
        "--seeds-file",
        type=Path,
        default=DEFAULT_SEEDS_FILE,
        help=f"Path to cached seed file (default: {DEFAULT_SEEDS_FILE})",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=DEFAULT_TIMEOUT_SECS,
        help=f"Per-canary timeout in seconds (default: {DEFAULT_TIMEOUT_SECS:g})",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Parse cfo.sh, compute LPT shard assignment, print summary, and exit without running nanocode-sim",
    )
    parser.add_argument(
        "-v",
        "--verbose",
        action="store_true",
        help="Print per-canary completion lines as they finish",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.jobs <= 0:
        parser.error("--jobs must be >= 1")
    if args.timeout <= 0:
        parser.error("--timeout must be > 0")

    all_rows = parse_cfo_canaries(args.cfo)
    if not all_rows:
        print(f"error: parsed 0 canary rows from {args.cfo}", file=sys.stderr)
        return 1

    cached = load_cached_seeds(args.seeds_file)
    shard_rows, shard_loads = lpt_shard(all_rows, args.shard, cached, args.discover)
    shard_str = f"{args.shard[0]}/{args.shard[1]}"

    if args.dry_run:
        bare = sum(1 for r in all_rows if r.kind_raw == "canary")
        colon = len(all_rows) - bare
        hi_count = sum(1 for r in shard_rows if r.scenario == "host_interrupt")
        cached_hits = sum(1 for r in shard_rows if r.name in cached)
        min_load = min(shard_loads)
        max_load = max(shard_loads)
        print(
            f"DRY-RUN parsed={len(all_rows)} (canary={bare}, canary:*={colon}) "
            f"shard={shard_str} shard_rows={len(shard_rows)} cached={cached_hits}/{len(shard_rows)} "
            f"host_interrupt={hi_count} jobs={args.jobs} mode={'discover' if args.discover else 'run'} "
            f"lpt_load_ms=min:{min_load:.1f},max:{max_load:.1f}"
        )
        if args.verbose:
            for r in shard_rows[:12]:
                flags = sanitize_flags(r)
                print(
                    f"  row#{r.index} line={r.line_no} {r.name} kind={r.kind_raw} "
                    f"seeds={r.seeds} scenario={r.scenario} flags={' '.join(flags)}"
                )
        return 0

    explicit_bin = args.binary is not None
    bin_arg = args.binary if explicit_bin else DEFAULT_BIN
    try:
        binary = resolve_binary(bin_arg, explicit_bin)
    except FileNotFoundError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    supports_stop_after = detect_stop_after(binary)
    t_start = time.monotonic()
    results: list[CanaryResult] = []

    with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
        future_map = {
            pool.submit(
                execute_canary,
                binary,
                row,
                cached.get(row.name),
                args.discover,
                args.timeout,
                supports_stop_after,
            ): row
            for row in shard_rows
        }
        for future in concurrent.futures.as_completed(future_map):
            res = future.result()
            results.append(res)
            if not res.caught:
                print(
                    f"MISSED {res.row.name} scenario={res.row.scenario} "
                    f"seeds=0..{res.row.seeds} reason={res.reason} :: {res.replay}",
                    flush=True,
                )
            elif args.verbose:
                print(
                    f"CAUGHT {res.row.name} seed={res.seed} mode={res.mode} "
                    f"dur={res.duration_s * 1000.0:.1f}ms",
                    flush=True,
                )

    wall_s = time.monotonic() - t_start
    total = len(shard_rows)
    caught = sum(1 for r in results if r.caught)
    missed = sum(1 for r in results if not r.caught)
    fallbacks = sum(1 for r in results if r.fallback)
    worker_cpu_s = sum(r.duration_s for r in results)

    if args.discover:
        out_entries = dict(cached) if args.shard[1] > 1 else {}
        for r in results:
            if r.caught and r.seed is not None:
                dur_ms = r.single_seed_ms if r.single_seed_ms is not None else r.duration_s * 1000.0
                prev = out_entries.get(r.row.name)
                if prev is None or dur_ms < prev.duration_ms:
                    out_entries[r.row.name] = CachedSeed(seed=r.seed, duration_ms=dur_ms)
        save_cached_seeds(args.seeds_file, out_entries)
        print(f"WROTE {len(out_entries)} seeds to {args.seeds_file}")

    slowest = sorted(results, key=lambda r: -r.duration_s)[:12]
    print("Top 12 slowest canaries:")
    for rank, r in enumerate(slowest, 1):
        seed_label = "-" if r.seed is None else str(r.seed)
        status = "caught" if r.caught else "MISSED"
        print(
            f"  {rank:2d}. {r.duration_s * 1000.0:8.1f} ms  seed={seed_label:<5} "
            f"[{r.mode}/{status}]  {r.row.scenario:<22} {r.row.name}"
        )

    print(
        f"CANARIES caught={caught}/{total} missed={missed} fallbacks={fallbacks} "
        f"wall={wall_s:.2f}s worker_cpu={worker_cpu_s:.2f}s "
        f"workers={args.jobs} shard={shard_str} stop_after={int(supports_stop_after)}"
    )
    return 0 if (missed == 0 and caught == total and total > 0) else 1


if __name__ == "__main__":
    sys.exit(main())
