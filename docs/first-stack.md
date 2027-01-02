# From a feature branch to reviewed pull requests

## Try the result first

Run `diffslice demo --html invoice.html` outside any project. Open the new file locally and follow the dependency links. The demo creates and removes an isolated example repository. Its final tree comparison covers the change contents. It runs no compiler.

## Choose a source once

Use a trusted project. Run **one row** from the table. Change the plan path for separate experiments. Keep it outside the worktree.

| Source | Save a review plan |
| --- | --- |
| Feature branch | `diffslice plan main..HEAD --strategy review --save-plan ../review.json` |
| Index | `diffslice plan --staged --strategy review --save-plan ../review.json` |
| Working tree including new files | `diffslice plan --uncommitted --strategy review --save-plan ../review.json` |
| Tracked working tree plus staged additions | `diffslice plan --uncommitted --no-untracked --strategy review --save-plan ../review.json` |

To compare strategies, replace `--strategy review --save-plan ../review.json` with `--compare` on the same row. For unfamiliar repositories use `--no-verify` and inspect the plan without submitting.

```sh
diffslice report --from-plan ../review.json --format html --output ../review.html
diffslice explain --from-plan ../review.json --slice 1
```

Compare the report's effective tree with the tree of the last generated branch using `git rev-parse "slice/invoice/03-api^{tree}"` with your actual branch name. For staged or working changes the target is a snapshot. Later edits are outside that plan. Save a fresh plan to include them.

## Open a GitHub stack

Start from a feature branch in the same repository as the intended base. Confirm that you can push, your GitHub CLI is authenticated and the stack commands are installed. Check your actual base branch and remote before proceeding.

```sh
git status --short
git remote -v
gh auth status
gh stack init --help
gh stack submit --help
diffslice apply --from-plan ../review.json --prefix slice/invoice --emit gh-stack --dry-run
```

Use this **instead of** first creating local branches with the same names. In a three-layer example, the expected PR chain looks like this.

| Review order | Head | Base |
| --- | --- | --- |
| 1 | slice/invoice/01-types | main |
| 2 | slice/invoice/02-core | slice/invoice/01-types |
| 3 | slice/invoice/03-api | slice/invoice/02-core |

Only proceed after checking the dry run and fresh verification. The next command creates local branches, initializes the stack and asks GitHub CLI to submit draft PRs. Add `--open` for ready-to-review PRs. Without `--submit`, DiffSlice stops after local setup.

```sh
diffslice apply --from-plan ../review.json --prefix slice/invoice --emit gh-stack --submit
```

## Check against GitHub

```sh
diffslice stack dashboard --prefix slice/invoice --base main
diffslice stack dashboard --prefix slice/invoice --base main --github OWNER/REPO
```

Replace OWNER/REPO with the intended same-repository target. The first command is offline. The second queries GitHub CLI for up to 100 PRs per head and skips forks. It prefers a single open PR, otherwise the most recent matching PR by number. A closed or merged PR can describe an older use of the same branch. Look for base and tip differences before acting. Omit `--base` to skip checking the first base. Add `--json` for structured rows.

If submission stops partway, check the dashboard and inspect the provider before retrying. A local undo cannot retract already pushed refs or PRs.

[Configuration](configuration.md) · [Recovery](recovery.md) · [README](../README.md)
## GitHub Actions dashboard

The 0.6 Action can include connected open PRs in its job summary. Start with the working CLI stack above and use a prefix reserved for that stack. In an **external repository** use the following workflow once the 0.6 release and its binaries are available.

```yaml
name: Invoice review
on: pull_request
permissions:
  contents: read
  pull-requests: read
jobs:
  review:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
          persist-credentials: false
      - uses: byd3n1z/diffslice@v0.6.0
        with:
          stack_prefix: slice/invoice
          no_verify: true
          post_comment: false
```

This reports connected open PRs as of the workflow run. It follows base and head branch names, shows draft status and identifies the event PR. It does not assume that a missing PR merged. Forks, unrelated branches and outdated event revisions do not get a dashboard. A cycle or ambiguous chain produces a warning. If GitHub CLI cannot read PRs, the original planning summary remains available.

To update a bot comment on that same PR, enable `post_comment` and grant `pull-requests: write` on a trusted workflow. The bot checks the event revision again before posting. Other PRs in the stack keep their previous comments until their own workflows run. The dashboard never merges, rebases or changes a PR base.
