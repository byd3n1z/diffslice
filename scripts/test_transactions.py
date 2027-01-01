"""Black-box writer races and cancellation in a disposable, remote-free repository."""
import argparse
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time


def exercise(binary, root):
    def git(*args):
        return subprocess.check_output(["git", *args], cwd=root)

    def snapshot():
        return (git("for-each-ref", "--format=%(refname) %(objectname)"),
                git("worktree", "list", "--porcelain"), (root / ".git/index").read_bytes())

    git("init", "-q", "-b", "main")
    git("config", "user.name", "Fixture")
    git("config", "user.email", "test@example.invalid")
    git("config", "commit.gpgsign", "false")
    (root / "check.cjs").write_text(
        "require('node:fs').writeFileSync(process.env.DS_READY,'started');"
        "setTimeout(()=>{}, 45000);", encoding="utf-8")
    git("add", ".")
    git("commit", "-qm", "base")
    git("checkout", "-qb", "topic")
    (root / "a.ts").write_text("export const a = 1\n", encoding="utf-8")
    (root / "b.ts").write_text("import { a } from './a'\nexport const b = a\n", encoding="utf-8")
    git("add", ".")
    git("commit", "-qm", "change")
    args = [binary, "--json", "apply", "main..HEAD", "--prefix", "trial", "--max-loc", "1"]
    before = snapshot()
    marker = root / "ready"
    windows = os.name == "nt"
    flags = subprocess.CREATE_NEW_PROCESS_GROUP if windows else 0
    proc = subprocess.Popen([*args, "--verify-cmd", "node check.cjs"], cwd=root,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            env=dict(os.environ, DS_READY=str(marker)), creationflags=flags)
    try:
        deadline = time.monotonic() + 60
        while not marker.exists() and time.monotonic() < deadline and proc.poll() is None:
            time.sleep(0.05)
        if not marker.exists():
            raise RuntimeError("Verifier never reached the synchronization point")
        proc.send_signal(signal.CTRL_BREAK_EVENT if windows else signal.SIGINT)
        out, err = proc.communicate(timeout=20)
        if proc.returncode != 4 or b"interrupted" not in out or snapshot() != before:
            raise RuntimeError(f"Cancellation left unexpected state: {proc.returncode}, {out}, {err}")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
    print("Cancellation preserved refs, index and worktree registrations.", flush=True)
    writers = [subprocess.Popen([*args, "--no-verify"], cwd=root, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE) for _ in range(2)]
    for writer in writers:
        writer.communicate(timeout=120)
    if sorted(w.returncode for w in writers) != [0, 4]:
        raise RuntimeError("Expected exactly one writer to succeed")
    branches = git("for-each-ref", "--format=%(refname)", "refs/heads/trial/").splitlines()
    if len(branches) != 2 or git("rev-parse", branches[-1].decode() + "^{tree}") != git("rev-parse", "HEAD^{tree}"):
        raise RuntimeError("Transaction left an incomplete stack")
    subprocess.run([binary, "undo"], cwd=root, check=True)
    if git("for-each-ref", "refs/heads/trial/") or snapshot()[1:] != before[1:]:
        raise RuntimeError("Undo failed to restore the original checkout")
    print("Concurrent writers produced one complete stack. Undo restored both branch names.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", type=Path, required=True)
    args = parser.parse_args()
    exe = args.bin.with_suffix(".exe") if os.name == "nt" else args.bin
    with tempfile.TemporaryDirectory(prefix="diffslice-txn-") as tmp:
        exercise(str(exe.resolve(strict=True)), Path(tmp))
