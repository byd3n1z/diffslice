"""Run a static plan on deterministic Git fixtures. No checkout or network.

Usage: python scripts/bench_scale.py path/to/baseline path/to/candidate
Git tracing adds overhead. Compare builds on an idle host, not in CI.
"""

import argparse
import ctypes
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time


def fixture(root, count):
    subprocess.run(["git", "init", "-q", "-b", "main", "--object-format=sha1"],
                   cwd=root, check=True)
    lines = [
        "commit refs/heads/main\ncommitter Test <example@example.invalid> "
        "1700000000 +0000\ndata 5\nbase\n\ncommit refs/heads/feature\n"
        "committer Test <example@example.invalid> 1700000001 +0000\n"
        "data 7\ntarget\nfrom refs/heads/main\n"
    ]
    for number in range(count):
        body = f"sample {number}\n" * 5
        lines.append(f"M 100644 inline docs/file-{number:04}.md\ndata {len(body)}\n{body}\n")
    lines.append("\ndone\n")
    subprocess.run(["git", "fast-import", "--quiet"], cwd=root, check=True,
                   input="".join(lines).encode("ascii"))


def peak_kib(proc):
    # Windows working set of the CLI only. Child Git processes excluded.
    if os.name != "nt":
        return None

    class MemoryCounters(ctypes.Structure):
        _fields_ = [("size", ctypes.c_uint32), ("faults", ctypes.c_uint32),
                    ("peak", ctypes.c_size_t), ("others", ctypes.c_size_t * 7)]

    counters = MemoryCounters()
    counters.size = ctypes.sizeof(counters)
    if ctypes.windll.psapi.GetProcessMemoryInfo(
            ctypes.c_void_p(int(proc._handle)), ctypes.byref(counters), counters.size):
        return counters.peak // 1024
    return None


def measure(binary, repo, trace):
    trace.write_bytes(b"")
    start = time.perf_counter()
    with subprocess.Popen([binary, "--json", "plan", "main..feature", "--no-verify"],
                          cwd=repo, env=dict(os.environ, GIT_TRACE2_EVENT=str(trace)),
                          stdout=subprocess.PIPE) as proc:
        stdout, _ = proc.communicate()
        elapsed = round((time.perf_counter() - start) * 1000)
        if proc.returncode:
            raise subprocess.CalledProcessError(proc.returncode, proc.args, stdout)
        peak = peak_kib(proc)
    report = json.loads(stdout)["report"]
    starts = sum(json.loads(line)["event"] == "start"
                 for line in trace.read_text(encoding="utf-8").splitlines())
    boundaries = [(s["tree_sha"], s["files"]) for s in report["slices"]]
    if not report["lossless_verified"] or boundaries[-1][0] != report["target_tree_sha"]:
        raise SystemExit("The final prefix does not reproduce the fixture target")
    if report["oracle_runs"] != 0:
        raise SystemExit("Expected static planning only")
    return boundaries, dict(binary=str(binary), elapsed_ms=elapsed,
                            planner_ms=report["duration_ms"], peak_cli_kib=peak,
                            lossless=report["lossless_verified"], oracle_runs=report["oracle_runs"],
                            git_starts=starts, trees=[tree for tree, _ in boundaries],
                            layer_sizes=[len(files) for _, files in boundaries])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path, nargs="+")
    args = parser.parse_args()
    for count in (100, 500, 2000):
        with tempfile.TemporaryDirectory() as parent:
            repo = Path(parent) / "fixture"
            repo.mkdir()
            fixture(repo, count)
            baseline = None
            for binary in args.binaries:
                layers, result = measure(binary.resolve(strict=True), repo, Path(parent) / "trace")
                print(json.dumps(dict(files=count, **result)), flush=True)
                if baseline is not None and layers != baseline:
                    raise SystemExit(f"Layer boundaries or trees changed at {count} files")
                baseline = layers


if __name__ == "__main__":
    main()
