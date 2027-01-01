"""Exercise a local review cycle in a disposable Git repository without a remote."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def demo(root, binary, pause, cast=None):
    # Record the actual commands and successful results. Compress pauses for
    # playback without changing the checks, stack operations or their order.
    frames = []
    def run(*cmd):
        return subprocess.check_output(cmd, cwd=root, text=True, encoding="utf-8").strip()

    def git(*args):
        return run("git", *args)

    def ds(*args):
        if pause:
            input("Press Enter to continue ")
        print("\n$ diffslice", *args, flush=True)
        output = run(binary, *args)
        clean = [arg for arg in args if arg != "--json"]
        if "--verify-cmd" in clean:
            clean[clean.index("--verify-cmd") + 1] = '"python check.py"'
        command = "$ diffslice " + " ".join(clean)
        if "--json" in args:
            data = json.loads(output)
            summary = [layer["branch"] for layer in data["emit"]["layers"]]
            frames.append((command, summary))
            return data
        print(output)
        if args[0] == "stack":
            # Print compact JSON without local environment details.
            summary = [line.strip() for line in output.splitlines()
                       if any(key in line for key in ('"branch"', '"status"', '"prefix"'))]
        else:
            summary = [line[:96] for line in output.splitlines() if line.strip()][:13]
        frames.append((command, summary))

    def commit(message):
        git("add", ".")
        git("commit", "-qm", message)

    def save(path, content):
        f = root / path
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_text(content + "\n", encoding="utf-8")

    git("init", "-q", "-b", "main")
    git("config", "user.name", "DiffSlice Demo")
    git("config", "user.email", "demo@example.invalid")
    git("config", "commit.gpgsign", "false")
    git("config", "core.autocrlf", "false")
    save("check.py", "from pathlib import Path\nif Path('src/core/calc.ts').exists():\n    assert Path('src/types/invoice.ts').is_file()")
    save(".gitignore", "plan.json")
    commit("Set up a small dependency check")
    git("checkout", "-qb", "feature")
    save("src/types/invoice.ts", "export interface Invoice { amount: number }")
    save("src/core/calc.ts", "import { Invoice } from '../types/invoice';\nexport const total = (i: Invoice) => i.amount;")
    save("docs/invoice.md", "Invoice totals")
    commit("Add invoice totals")
    git("checkout", "-q", "main")
    save("README.md", "Billing")
    commit("Advance main independently")
    git("checkout", "-q", "feature")
    check = ["--verify-cmd", f'"{Path(sys.executable).as_posix()}" check.py']
    ds("plan", "main..feature", "--max-loc", "1", "--save-plan", "plan.json", *check)
    ds("report", "--from-plan", "plan.json")
    applied = ds("--json", "apply", "--from-plan", "plan.json", "--prefix", "slice/demo", *check)
    branches = [layer["branch"] for layer in applied["emit"]["layers"]]
    if len(branches) < 2 or git("rev-parse", branches[-1] + "^{tree}") != git("rev-parse", "feature^{tree}"):
        raise RuntimeError("Expected multiple branches reproducing the feature tree")
    ds("stack", "status", "--prefix", "slice/demo")
    git("checkout", "-q", "--detach", branches[-1])
    save("docs/invoice.md", "Invoice totals in cents")
    ds("absorb", "--prefix", "slice/demo", *check)
    if git("show", branches[-1] + ":docs/invoice.md") != "Invoice totals in cents":
        raise RuntimeError("Review fix missing")
    before = [git("rev-parse", branch) for branch in branches]
    ds("restack", "--prefix", "slice/demo", "--onto", "main", *check)
    git("merge-base", "--is-ancestor", "main", branches[-1])
    ds("undo")
    if before != [git("rev-parse", branch) for branch in branches]:
        raise RuntimeError("Undo did not restore the stack")
    verified = "Verified the feature tree, review fix, rebase and undo."
    print(verified)
    if cast:
        with cast.open("x", encoding="utf-8") as out:
            def record(value):
                print(json.dumps(value, ensure_ascii=False), file=out)
            record({"version": 2, "width": 104, "height": 22, "duration": 45,
                    "title": "DiffSlice 0.5 · invoice review · condensed output"})
            for index, (command, lines) in enumerate(frames):
                t = index * 6
                title = f"DiffSlice  ·  Invoice review  ·  {index+1}/{len(frames)}"
                record([t, "o", "\x1b[2J\x1b[H\x1b[1;36m" + title + "\x1b[0m\r\n\r\n"])
                record([t+0.4, "o", command + "\r\n\r\n"])
                record([t+1.2, "o", "\r\n".join(lines[:13]) + "\r\n"])
            record([42, "o", "\r\n\x1b[1;32m" + verified + "\x1b[0m\r\n"])
            record([45, "o", "\r\n"])


if __name__ == "__main__":
    # A Windows CI pipe may default to CP1252. Reports contain Unicode (e.g. U+2212).
    sys.stdout.reconfigure(encoding="utf-8")
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--pause", action="store_true")
    parser.add_argument("--cast", type=Path, help="write a 45-second local asciicast with selected output")
    args = parser.parse_args()
    exe = args.bin.with_suffix(".exe") if os.name == "nt" else args.bin
    with tempfile.TemporaryDirectory(prefix="diffslice-demo-") as tmp:
        demo(Path(tmp), str(exe.resolve(strict=True)), args.pause, args.cast)
