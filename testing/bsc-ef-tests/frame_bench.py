"""Compare matched EIP-8141 transfers using the local BSC pool, builder and importer."""

import argparse
import csv
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
from statistics import median
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
SCHEMES = ("ecdsa", "leansphincs")
STAGES = ("verify", "decode", "admission", "build", "seal_encode", "import")
TEST = ["--ignored", "--exact", "performance::matched_transfers", "--test-threads=1", "--nocapture"]
BUILD = ["cargo", "test", "--locked", "--release", "-p", "bsc-ef-tests",
         "--features", "frame-bench", "--test", "local_frame", "--no-run",
         "--message-format=json-render-diagnostics"]


def command(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def compile_test(env):
    output = subprocess.check_output(BUILD, cwd=ROOT, env=env, text=True)
    artifacts = [json.loads(line) for line in output.splitlines()]
    binary, = [Path(a["executable"]) for a in artifacts
               if a.get("executable") and a["target"]["name"] == "local_frame"]
    return binary


def cpu_model():
    if platform.system() == "Darwin":
        result = subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True)
        return result.stdout.strip() or platform.machine()
    info = Path("/proc/cpuinfo")
    if info.exists():
        for line in info.read_text().splitlines():
            if line.startswith(("model name", "Hardware")):
                return line.partition(":")[2].strip()
    return platform.processor()


def metadata(args, binary, env):
    lock = ROOT / "Cargo.lock"
    sources = set(re.findall(r'^source = "git\+([^"]+)"', lock.read_text(), re.M))
    return {
        "started_utc": datetime.now(timezone.utc).isoformat(),
        "revision": command("git", "rev-parse", "HEAD"),
        "dirty": bool(command("git", "status", "--porcelain", "--untracked-files=normal")),
        "lock_sha256": digest(lock), "binary_sha256": digest(binary),
        "dependencies": sorted(s for s in sources if any(k in s.lower() for k in
                               ("reth", "evm2", "alloy", "eips", "leanvm"))),
        "platform": platform.platform(), "cpu": cpu_model(), "logical_cpus": os.cpu_count(),
        "rust": command("rustc", "-vV"), "cargo": command("cargo", "-V"), "build": BUILD,
        "settings": {k: v for k, v in env.items() if k.startswith("CARGO_PROFILE_RELEASE_")
                     or k in ("RAYON_NUM_THREADS", "CARGO_INCREMENTAL", "RUSTFLAGS")},
        "fresh_pairs": args.fresh_pairs, "batches": args.batches, "samples": args.samples, "warmup": args.warmup,
    }


def check(condition, message):
    if not condition:
        raise ValueError(message)


def summarize(data, stages=STAGES):
    batch, samples, warmup = (data[k] for k in ("batch", "samples", "warmup"))
    rows = data["rows"]
    check(not data["debug_assertions"], "need an optimized binary")
    check(len(rows) == 2 * (samples + warmup), "incomplete run")
    check(len({tx for ids in data["tx_ids"] for tx in ids}) == 2 * batch, "duplicate ID")
    measured = {name: [] for name in SCHEMES}
    hashes = {}
    for i, row in enumerate(rows):
        pair, position = divmod(i, 2)
        name = SCHEMES[(pair + position) % 2]
        check((row["iteration"], row["position"], row["scheme"], row["warmup"], row["count"])
              == (pair, position, name, pair < warmup, batch), "unpaired sample")
        check(row["block_hash"] == hashes.setdefault(name, row["block_hash"]), "block changed")
        check(all(row["stages"][s]["wall_ns"] > 0 for s in stages), "invalid time")
        if not row["warmup"]:
            measured[name].append(row)
    for stage in stages:
        wall = {name: [row["stages"][stage]["wall_ns"] / 1000 for row in measured[name]]
                for name in SCHEMES}
        ratios = [d / c for c, d in zip(wall["ecdsa"], wall["leansphincs"])]
        for name in SCHEMES:
            times = wall[name]
            p50 = median(times)
            first = measured[name][0]
            yield {
                "batch": batch, "stage": stage, "scheme": name, "samples": samples,
                "p50_us": round(p50, 3), "p95_us": round(sorted(times)[math.ceil(.95*samples)-1], 3),
                "median_cpu_us": median(row["stages"][stage]["cpu_us"] for row in measured[name]),
                "tx_per_s_at_p50": round(batch * 1e6 / p50, 1),
                "paired_pq_over_ec": round(median(ratios), 4),
                "tx_bytes_total": first["tx_bytes"], "block_bytes": first["block_bytes"],
                "user_gas": first["user_gas"], "block_gas": first["block_gas"],
            }


def fresh_imports(binary, env, raw, data, pairs):
    # Keep each trial in its own process with no prior user transactions.
    by_scheme = {row["scheme"]: row for row in data["rows"]}
    rows = []
    with tempfile.TemporaryDirectory() as scratch:
        for pair in range(pairs):
            for position in range(2):
                name = SCHEMES[(pair + position) % 2]
                report = Path(scratch) / f"{pair}-{name}.json"
                child = dict(env, FRAME_BENCH_OUTPUT=str(report),
                             FRAME_BENCH_IMPORT=str(raw.with_suffix(f".{name}.rlp")))
                subprocess.run([binary, *TEST], cwd=ROOT, env=child, check=True,
                               stdout=subprocess.DEVNULL)
                measured = json.loads(report.read_text())
                original = by_scheme[name]
                check(measured["block_hash"] == original["block_hash"], "wrong replayed block")
                rows.append(dict(original, iteration=pair, position=position, warmup=False,
                                 stages={"fresh_import": measured["import"]}))
    result = {key: data[key] for key in ("batch", "parent", "debug_assertions", "tx_ids")}
    result.update(warmup=0, samples=pairs, rows=rows)
    raw.with_suffix(".fresh.json").write_text(json.dumps(result) + "\n")
    return summarize(result, ("fresh_import",))


def run(args):
    out = args.output.resolve()
    env = dict(os.environ, CARGO_PROFILE_RELEASE_LTO="off", CARGO_INCREMENTAL="0",
               RAYON_NUM_THREADS=str(args.threads))
    env.pop("FRAME_BENCH_IMPORT", None)
    binary = compile_test(env)
    manifest = metadata(args, binary, env)
    out.mkdir(parents=True, exist_ok=False)
    (out / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    summary = []
    for batch in args.batches:
        raw = out / f"batch-{batch}.json"
        env.update(FRAME_BENCH_BATCH=str(batch), FRAME_BENCH_WARMUP=str(args.warmup),
                   FRAME_BENCH_SAMPLES=str(args.samples), FRAME_BENCH_OUTPUT=str(raw))
        subprocess.run([binary, *TEST], cwd=ROOT, env=env, check=True)
        data = json.loads(raw.read_text())
        check((data["batch"], data["samples"], data["warmup"], data["rayon_threads"])
              == (batch, args.samples, args.warmup, args.threads), "wrong run parameters")
        summary.extend(summarize(data))
        if args.fresh_pairs:
            summary.extend(fresh_imports(binary, env, raw, data, args.fresh_pairs))
    with (out / "summary.csv").open("w", newline="") as stream:
        writer = csv.DictWriter(stream, fieldnames=summary[0].keys())
        writer.writeheader()
        writer.writerows(summary)
    print("Batch   Stage          ECDSA p50 us    leanSPHINCS p50 us   Median paired ratio")
    for ec, pq in zip(summary[::2], summary[1::2]):
        print(f"{ec['batch']:5}   {ec['stage']:12} {ec['p50_us']:14.3f} "
              f"{pq['p50_us']:20.3f} {ec['paired_pq_over_ec']:20.2f}x")
    print(out)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True, help="new results directory")
    parser.add_argument("--batches", type=int, nargs="+", default=[1, 16, 32])
    parser.add_argument("--warmup", type=int, default=10, help="excluded pairs per batch size")
    parser.add_argument("--samples", type=int, default=100, help="measured pairs per batch size")
    parser.add_argument("--fresh-pairs", type=int, default=0,
                        help="optional import-only pairs, new process per sample")
    parser.add_argument("--threads", type=int, default=1, help="Rayon worker count")
    args = parser.parse_args()
    if args.output.exists():
        parser.error("choose a new output directory")
    if not all(1 <= n <= 32 for n in args.batches) or len(set(args.batches)) != len(args.batches):
        parser.error("batch sizes must be distinct integers from 1 to 32")
    if not 0 <= args.warmup <= 1000 or not 2 <= args.samples <= 10000 or args.samples % 2:
        parser.error("use 0–1000 warm-up pairs and an even number of 2–10000 measured pairs")
    if not 0 <= args.fresh_pairs <= 1000 or args.fresh_pairs % 2:
        parser.error("use an even number of 0–1000 fresh import pairs")
    if args.threads < 1:
        parser.error("threads must be positive")
    run(args)
