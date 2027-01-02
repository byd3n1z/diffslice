"""DiffSlice's composite Action. Keep repository analysis separate from publication."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

MARKER = "<!-- diffslice-plan -->"


def same_repo(pr):
    return bool(pr and (pr["head"].get("repo") or {}).get("full_name") == os.environ["GITHUB_REPOSITORY"])


def git_commit(ref):
    return subprocess.check_output(
        ["git", "rev-parse", "--verify", "--end-of-options", ref + "^{commit}"],
        text=True
    ).strip()


def plan_args(pr):
    env = os.environ
    if env["GITHUB_EVENT_NAME"] == "pull_request_target":
        raise ValueError("Use pull_request with a read-only checkout")
    if pr:
        base, head = pr["base"]["sha"], pr["head"]["sha"]
        for expected in (base, head):
            if git_commit(expected) != expected:
                raise ValueError("PR object unavailable. Use fetch-depth: 0")
    else:
        base, head = git_commit(env["BASE"] or "origin/main"), git_commit("HEAD")
    args = [str(Path(env["RUNNER_TEMP"]) / "diffslice-bin" / "diffslice"),
            "plan", f"{base}..{head}", "--format", "github-comment",
            "--max-loc", str(int(env["MAX_LOC"])), "--max-slices", str(int(env["MAX_SLICES"]))]
    if pr:
        args.append("--base-owners")
    if env["NO_VERIFY"] != "false" or (pr and not same_repo(pr)):
        args.append("--no-verify")
    else:
        args.append("--verify")
        if env["VERIFY_CMD"]:
            args.extend(["--verify-cmd", env["VERIFY_CMD"]])
    if env["SPLIT_NEW_FILES"] == "true":
        args.append("--split-new-files")
    return args


def plan(pr):
    args = plan_args(pr)
    proc = subprocess.run(args, capture_output=True, text=True, encoding="utf-8", errors="replace")
    if proc.returncode or not proc.stdout.startswith(MARKER):
        raise SystemExit("Planning failed. Check revision availability, diff and verification policy locally.")
    body = proc.stdout
    if pr:
        body += f'\n\nSource revision `{pr["head"]["sha"]}`\n'
    with tempfile.NamedTemporaryFile(dir=os.environ["RUNNER_TEMP"], mode="w", encoding="utf-8",
                                     suffix=".md", delete=False) as report:
        report.write(body)
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as out:
        print("comment_path=" + report.name, file=out)
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as out:
        out.write(body)


def api(*args):
    return json.loads(subprocess.check_output(["gh", "api", *args], stderr=subprocess.PIPE, timeout=30))


def stack_table(pr, prefix, pulls):
    """Link the connected open PRs in review order. Never infer a merge from a missing PR."""
    prefix = prefix.rstrip("/") + "/"
    if prefix == "/" or not pr["head"]["ref"].startswith(prefix):
        return ""
    branches = {}
    for item in pulls:
        head = item["head"]["ref"]
        if not same_repo(item) or not head.startswith(prefix):
            continue
        if head in branches:
            return "\n\nMultiple open PRs share a head. Check the PR bases manually.\n"
        branches[head] = item
    current = branches.get(pr["head"]["ref"])
    if not current or current["number"] != pr["number"] or any(
        current[key]["sha"] != pr[key]["sha"] for key in ("head", "base")
    ):
        return ""
    # A shared external base does not make two independent stacks siblings.
    chain = [current]
    seen = {current["number"]}
    while (parent := branches.get(chain[0]["base"]["ref"])) is not None:
        if parent["number"] in seen:
            return "\n\nCycle detected. Review the PR bases manually.\n"
        chain.insert(0, parent)
        seen.add(parent["number"])
    for item in chain:
        children = [p for p in branches.values() if p["base"]["ref"] == item["head"]["ref"]]
        if len(children) > 1:
            return "\n\nMultiple PRs target the same layer. Check the PR bases manually.\n"
        if children and children[0]["number"] not in seen:
            chain.append(children[0])
            seen.add(children[0]["number"])
    lines = ["", "", "### Open PRs · base first", "", "| PR | Base | State | Revision |", "|---|---|---|---|"]
    for pos, item in enumerate(chain):
        number = int(item["number"])
        label = f"#{number}" + (" (here)" if number == pr["number"] else "")
        base = f"#{int(chain[pos-1]['number'])}" if pos else "Outside open stack"
        state = "Draft" if item.get("draft") else "Open"
        sha = item["head"]["sha"]
        if len(sha) not in (40, 64) or any(c not in "0123456789abcdef" for c in sha):
            raise ValueError("Bad revision")
        lines.append(f"| {label} | {base} | {state} | `{sha[:10]}` |")
    return "\n".join(lines) + "\n"


def dashboard(pr):
    if os.environ["GITHUB_EVENT_NAME"] != "pull_request" or not same_repo(pr):
        return
    prefix = os.environ["STACK_PREFIX"].strip()
    if not prefix or not pr["head"]["ref"].startswith(prefix.rstrip("/") + "/"):
        return
    path = Path(os.environ["COMMENT_PATH"])
    body = path.read_text(encoding="utf-8")
    footer = f'\n\nSource revision `{pr["head"]["sha"]}`\n'
    if not body.startswith(MARKER) or not body.endswith(footer):
        raise ValueError("Unexpected plan revision")
    try:
        pages = api(f'repos/{os.environ["GITHUB_REPOSITORY"]}/pulls?state=open&per_page=100',
                    "--paginate", "--slurp")
        table = stack_table(pr, prefix, (item for page in pages for item in page))
    except (subprocess.SubprocessError, OSError, ValueError, KeyError, TypeError):
        print("Stack lookup unavailable. Keeping the local plan.")
        return
    if not table:
        return
    with tempfile.NamedTemporaryFile(dir=os.environ["RUNNER_TEMP"], mode="w", encoding="utf-8",
                                     suffix=".md", delete=False) as report:
        report.write(body.removesuffix(footer) + table + footer)
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as out:
        print("comment_path=" + report.name, file=out)
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as out:
        out.write(table)


def comment(pr):
    if os.environ["GITHUB_EVENT_NAME"] != "pull_request" or not same_repo(pr):
        return
    repo = os.environ["GITHUB_REPOSITORY"]
    number = int(pr["number"])
    path = Path(os.environ["COMMENT_PATH"])
    body = path.read_text(encoding="utf-8")
    if not body.startswith(MARKER) or not body.endswith(f'Source revision `{pr["head"]["sha"]}`\n'):
        raise ValueError("Report does not correspond to event")
    if len(body) > 65000:
        print("Report too large for a comment. See the job summary.")
        return
    try:
        pages = api(f"repos/{repo}/issues/{number}/comments", "--paginate", "--slurp")
        matches = [int(c["id"]) for page in pages for c in page
                   if c["user"]["login"] == "github-actions[bot]" and c["body"].startswith(MARKER)]
        if len(matches) > 1:
            print("Ambiguous bot comments. See the job summary.")
            return
        current = api(f"repos/{repo}/pulls/{number}")
        if any(current[key]["sha"] != pr[key]["sha"] for key in ("head", "base")):
            print("The PR changed. Skipping obsolete report.")
            return
        if matches:
            endpoint, method = f"repos/{repo}/issues/comments/{matches[0]}", "PATCH"
        else:
            endpoint, method = f"repos/{repo}/issues/{number}/comments", "POST"
        api("-X", method, endpoint, "-F", f"body=@{path}")
    except (subprocess.SubprocessError, OSError, ValueError, KeyError, TypeError):
        print("Could not confirm comment state or permissions. See the job summary.")


if __name__ == "__main__":
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text(encoding="utf-8"))
    {"plan": plan, "dashboard": dashboard, "comment": comment}[sys.argv[1]](event.get("pull_request"))
