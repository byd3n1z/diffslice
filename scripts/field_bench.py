"""Run only on prepared, trusted repositories. Never clones or publishes anything."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shlex
import shutil
import statistics
import subprocess
import tempfile
from time import perf_counter

CORPUS = json.loads(Path(__file__).with_name("corpus.json").read_text(encoding="utf-8"))


def run(cmd, cwd, env=None):
    pro = subprocess.run(cmd, cwd=cwd, capture_output=True, timeout=1800, env=env)
    if pro.returncode:
        raise RuntimeError(f"{cmd[0]} exited {pro.returncode}: " + (pro.stderr or pro.stdout).decode(errors="replace")[-1000:])
    return pro.stdout.decode(errors="replace").strip()


def validate_tree(repo, sha, check, target_dir):
    with tempfile.TemporaryDirectory(prefix="independent-", dir=target_dir.parent) as tmp:
        root = Path(tmp)
        index = dict(os.environ, GIT_INDEX_FILE=str(root / "index"))
        run(["git", "read-tree", sha], repo, index)
        tree = root / "source"
        tree.mkdir()
        run(["git", "checkout-index", "--all", "--prefix=" + tree.as_posix() + "/"], repo, index)
        if check[0] == "tsc" and (repo / "node_modules").is_dir():
            # TypeScript also resolves modules in ancestor directories. Keep
            # a separate copy outside the Git tree for every validation run.
            deps = target_dir.parent / "node_modules"
            if not deps.exists():
                shutil.copytree(repo / "node_modules", deps)
        run([shutil.which(check[0]) or check[0], *check[1:]], tree,
            dict(os.environ, CARGO_TARGET_DIR=str(target_dir)))


def sample(binary, repo, case, profile, target):
    command = [binary, "--json", "plan", case["base"] + ".." + case["head"],
               "--max-loc", str(case["loc"])]
    if profile == "static":
        command.append("--no-verify")
    else:
        command.extend(["--verify", "--cache", profile, "--oracle-timeout", "900"])
        if case["check"][0] != "cargo":
            # Quote the caret so cmd.exe does not consume Go's start anchor.
            line = (subprocess.list2cmdline(case["check"]).replace("-run=^$", '"-run=^$"')
                    if os.name == "nt" else shlex.join(case["check"]))
            command.extend(["--verify-cmd", line])
    start = perf_counter()
    plan = run(command, repo)
    elapsed = round((perf_counter() - start) * 1000, 2)
    result = json.loads(plan)
    report = result["report"]
    layers = report["slices"]
    if not report["lossless_verified"] or layers[-1]["tree_sha"] != target:
        raise ValueError("Target tree mismatch")
    evidence = {ev["index"]: ev for ev in report["evidence"]}
    if len(evidence) != len(report["evidence"]):
        raise ValueError("Duplicate verification record")
    verified = sum(
        bool(ev["tree_sha"] == layer["tree_sha"] and ev["result"] == "clean"
             and ev["coverage"] == "full" and ev["checks"])
        for layer in layers if (ev := evidence.get(layer["index"]))
    )
    if profile != "static" and verified != len(layers):
        raise ValueError(f"Only {verified}/{len(layers)} slices have clean evidence")
    return {"plan_id": report.get("plan_id"), "metrics": report.get("metrics"), "profile": profile, "elapsed_ms": elapsed, "verified": verified, "total": len(layers),
            "files": result["total_files"], "units": result["total_units"], "edges": result["graph_edges"],
            "largest": max(layer["added_lines"] + layer["removed_lines"] for layer in layers),
            "mixed_owner_slices": sum(len(layer.get("owners", [])) > 1 for layer in layers),
            "oracle_runs": report["oracle_runs"], "cache_hits": report["oracle_cache_hits"],
            "trees": [layer["tree_sha"] for layer in layers], "evidence": report["evidence"]}


def measure(args, result):
    repo = args.repo.resolve(strict=True)
    binary = args.bin.resolve(strict=True)
    case = CORPUS[args.case]
    base, head = case["base"], case["head"]
    run(["git", "merge-base", "--is-ancestor", base, head], repo)
    target = run(["git", "rev-parse", head + "^{tree}"], repo)
    result.update(binary=run([binary, "--version"], repo), platform=platform.platform(),
                  git=run(["git", "version"], repo), case=case, target=target,
                  dependency_blob=run(["git", "rev-parse", head + ":" + case["lock"]], repo),
                  tool=run([shutil.which(case["tool"][0]) or case["tool"][0], *case["tool"][1:]], repo),
                  binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest())
    os.environ.update(CARGO_NET_OFFLINE="true", GOPROXY="off", GOTOOLCHAIN="local")
    with tempfile.TemporaryDirectory(prefix="field-") as tmp:
        target_dir = Path(tmp) / "independent"
        if args.smoke:
            os.environ["GOCACHE"] = str(Path(tmp) / "go-shared")
        validate_tree(repo, target, case["check"], target_dir)
        for profile in ("static", "off", "on"):
            for n in range(args.runs):
                cache = Path(tmp) / (f"{profile}-{n}" if args.cold else profile)
                os.environ.update(CARGO_TARGET_DIR=str(cache / "cargo"), GOCACHE=str(cache / "go"))
                if args.smoke:
                    os.environ["GOCACHE"] = str(Path(tmp) / "go-shared")
                if args.cold and case["check"][0] == "cargo":
                    os.environ["DIFFSLICE_CARGO_TARGET_DIR"] = str(cache / "cargo")
                if not args.cold and not args.smoke and n == 0:
                    sample(binary, repo, case, profile, target)
                value = sample(binary, repo, case, profile, target)
                for sha in value["trees"]:
                    if profile != "static":
                        validate_tree(repo, sha, case["check"], target_dir)
                result["samples"].append(value)
                print(f"{profile} {n+1}/{args.runs} independently compared, {value['verified']}/{value['total']} clean", flush=True)
            rows = [s for s in result["samples"] if s["profile"] == profile]
            times = [s["elapsed_ms"] for s in rows]
            result["stats"][profile] = dict(median_ms=statistics.median(times), min_ms=min(times), max_ms=max(times))
            if len(times) >= 20:
                result["stats"][profile]["p95_ms"] = statistics.quantiles(times, n=100, method="inclusive")[94]
    checked_trees = {tuple(v["trees"]) for v in result["samples"] if v["profile"] != "static"}
    if len(checked_trees) != 1:
        raise ValueError("Checked partitions differ across runs or cache modes")
    result["status"] = "passed"


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--case", choices=CORPUS.keys(), required=True)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--repo", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--cold", action="store_true", help="fresh Cargo and Go build caches per sample")
    parser.add_argument("--smoke", action="store_true", help="one correctness pass per profile without timing warm-ups")
    parser.add_argument("--runs", type=int, default=3)
    options = parser.parse_args()
    if options.runs < 1:
        parser.error("runs must be positive")
    if options.smoke:
        if options.cold:
            parser.error("--smoke and --cold conflict")
        options.runs = 1
    report = dict(status="incomplete", samples=[], stats={}, cold=options.cold, smoke=options.smoke)
    with options.out.open("x", encoding="utf-8") as output:
        try:
            measure(options, report)
        finally:
            json.dump(report, output, indent=2)
    print(json.dumps(report["stats"], indent=2))
