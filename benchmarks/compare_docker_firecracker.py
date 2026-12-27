#!/usr/bin/env python3
"""Compare cold-start latency of Docker containers, Firecracker microVMs, and agent-microvm.

Measures wall-clock time for each command to run a trivial workload and exit.
Each runner is optional; missing tools are reported and skipped.

Usage:
  benchmarks/compare_docker_firecracker.py --iterations 20 \
      --agent-bin target/release/agent-microvm --kernel kernel/vmlinux --initrd guest/initrd.cpio.gz
"""
import argparse
import csv
import json
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path


def timed(cmd, timeout=120):
    t0 = time.perf_counter()
    try:
        r = subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=timeout)
        ok = r.returncode == 0
        err = r.stderr.decode(errors="replace")[-300:]
    except subprocess.TimeoutExpired:
        ok, err = False, "timeout"
    return (time.perf_counter() - t0) * 1000.0, ok, err


def runners(args):
    out = {}
    if shutil.which("docker"):
        out["docker"] = ["docker", "run", "--rm", "--network", "none", "alpine:3.20", "true"]
    if args.agent_bin and args.kernel and args.initrd:
        out["agent-microvm"] = [
            args.agent_bin, "boot", "--kernel", args.kernel, "--initrd", args.initrd,
            "--cmdline", "console=ttyS0 reboot=t panic=-1 noapic nokaslr agent.cmd=true",
        ]
    if args.firecracker_config:
        fc = shutil.which("firecracker")
        if fc:
            out["firecracker"] = [fc, "--no-api", "--config-file", args.firecracker_config]
        else:
            print("firecracker binary not found on PATH; skipping", file=sys.stderr)
    return out


def summarize(samples):
    s = sorted(samples)
    p = lambda q: s[min(len(s) - 1, int(q * len(s)))]
    return {
        "n": len(s),
        "mean_ms": round(statistics.fmean(s), 2),
        "p50_ms": round(p(0.50), 2),
        "p95_ms": round(p(0.95), 2),
        "min_ms": round(s[0], 2),
        "max_ms": round(s[-1], 2),
    }


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--iterations", type=int, default=20)
    ap.add_argument("--agent-bin", default="target/release/agent-microvm")
    ap.add_argument("--kernel")
    ap.add_argument("--initrd")
    ap.add_argument("--firecracker-config")
    ap.add_argument("--out-dir", default="benchmarks/results")
    args = ap.parse_args()

    cmds = runners(args)
    if not cmds:
        print("no runners available; nothing to compare", file=sys.stderr)
        return 1

    results, raw = {}, []
    for name, cmd in cmds.items():
        samples, failures = [], 0
        for i in range(args.iterations):
            ms, ok, err = timed(cmd)
            raw.append({"runner": name, "iteration": i, "ms": round(ms, 2), "ok": ok})
            if ok:
                samples.append(ms)
            else:
                failures += 1
                if failures == 1:
                    print(f"[{name}] first failure: {err.strip()}", file=sys.stderr)
        results[name] = summarize(samples) | {"failures": failures} if samples else {"failures": failures, "n": 0}

    out = Path(args.out_dir)
    out.mkdir(parents=True, exist_ok=True)
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    with open(out / f"compare-{stamp}.csv", "w", newline="") as f:
        w = csv.DictWriter(f, fieldnames=["runner", "iteration", "ms", "ok"])
        w.writeheader()
        w.writerows(raw)
    print(json.dumps(results, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
