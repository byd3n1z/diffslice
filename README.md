<div align="center">

# DiffSlice

**Turn one large diff into a stack of small pull requests.**<br>
Plan locally, check each step with your own toolchain and verify the final Git tree.

[![CI](https://github.com/byd3n1z/diffslice/actions/workflows/ci.yml/badge.svg)](https://github.com/byd3n1z/diffslice/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/byd3n1z/diffslice?style=flat-square&color=087f73)](https://github.com/byd3n1z/diffslice/releases)
[![DiffSlice PR Stack Plan on GitHub Marketplace](https://img.shields.io/badge/GitHub-Marketplace-c45500?style=flat-square&logo=github&logoColor=white)](https://github.com/marketplace/actions/diffslice-pr-stack-plan)
[![Rust 1.96+](https://img.shields.io/badge/Rust-1.96%2B-98552f?style=flat-square)](Cargo.toml)
[![MIT or Apache 2.0](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-485269?style=flat-square)](#license)

[Quickstart](#quickstart) · [Try a real diff](#try-a-real-diff) · [Review fixes](#review-fixes) · [Checks](#what-the-checks-prove) · [Agents](#coding-agents) · [CI](#continuous-integration) · [Upgrading](#upgrading-from-04)

</div>

```sh
diffslice plan main..HEAD --no-verify
```

Imagine a billing PR that adds an invoice type, a tax calculation and an API endpoint. A reviewer wants to settle the rounding rule before reading the HTTP handler. DiffSlice can give each decision its own diff.

```text
main
 └─ 01  Invoice type      What fields are required?
     └─ 02  Tax rules     Where do we round a fractional cent?
         └─ 03  API       What does the client receive?
```

Each branch builds on the previous one. Review **02 against 01** to see just the calculation. The last branch contains the entire feature. This is one possible split. Dependencies and compiler errors can force changes to stay together.

**Start with a plan.** The command above inspects your changes without creating branches or running compiler checks. Use `apply` when you want local branches. Publishing is a separate decision.

## Quickstart

**New in 0.6** · [First GitHub stack](docs/first-stack.md) · [Configuration](docs/configuration.md) · [Recovery](docs/recovery.md) · [Roadmap](ROADMAP.md)

Open [docs/index.html](docs/index.html) locally to build a set of commands for your source, strategy and verification settings. The page works offline and never runs a command.

Already built the CLI? Run this anywhere with Git installed. Open the generated report in a browser to inspect the changes and follow links between slices. No network access or Python installation is required for this demo.

```sh
diffslice demo --html invoice.html
```

Inside your project, preview settings with `diffslice init --dry-run`. Run `diffslice init` for guided setup. Existing configuration files are never overwritten.

This guide covers the **0.6.0 source checkout**. For older binaries, use the README at the corresponding release tag. Install Git and put your project's build tools on `PATH` if you want to run checks. Get a binary from [GitHub Releases](https://github.com/byd3n1z/diffslice/releases), verify it against `SHA256SUMS.txt` and put `diffslice` on `PATH`. You can also build this checkout with Rust 1.96+ using `cargo install --path . --locked`.

**Want to try the complete local write and undo cycle?** From a DiffSlice source checkout with Git and Python 3.11+, run the [invoice demo](scripts/demo.py). It creates a temporary repository, plans the change, writes a Markdown report, creates branches, shows stack status, absorbs a fix, restacks and undoes the last operation. It cleans up afterward. Add `--pause` to step through each command or `--cast invoice.cast` to save a 45-second terminal replay with selected output and condensed timing.

```sh
python3 scripts/demo.py --bin target/release/diffslice
```

Replace `target/release/diffslice` with the path to your binary. On Windows, use `py -3` and the path to `diffslice.exe`.

<details>
<summary>Install this checkout, use a platform installer, or build without the TUI</summary>

To omit the terminal editor, build from the root of your checkout with the default features disabled.

```sh
cargo install --path . --locked --no-default-features
```

For a published release, inspect and run the installer for your platform. The scripts fetch a release archive and verify its checksum. Set `DIFFSLICE_VERSION` to a published tag to pin the version. For an offline install, set it to the exact tag and point `DIFFSLICE_ARCHIVE_DIR` to the folder containing the archive and checksum file.

| Platform | Archive target | Installer from this checkout |
| --- | --- | --- |
| Linux x86-64 | `x86_64-unknown-linux-gnu` | [`bash scripts/install.sh`](scripts/install.sh) |
| macOS Apple Silicon or Intel | `aarch64-apple-darwin` or `x86_64-apple-darwin` | [`bash scripts/install.sh`](scripts/install.sh) |
| Windows x86-64 | `x86_64-pc-windows-msvc` | [`.\scripts\install.ps1`](scripts/install.ps1) in PowerShell |

Starting with 0.6, Windows releases also include a standalone Scoop manifest. Download `diffslice.json` from the same release, inspect the version, archive URL and hash, then run `scoop install .\diffslice.json` in the download directory. The manifest requires the published ZIP. For an unpublished build, extract the ZIP directly. See [installation and updates](docs/installation.md).

If you use `cargo-binstall`, this repository includes [archive metadata](Cargo.toml). Check `diffslice --version` before using examples from a newer checkout. For shell completions, run `diffslice completions --help`.

</details>

### 1. Pick the change

Run one of these in your project. Replace `main` with the branch you plan to merge into.

| Input | Static preview |
| --- | --- |
| Feature commits since the common ancestor with `main` | `diffslice plan main..HEAD --no-verify` |
| Staged changes relative to `HEAD` | `diffslice plan --staged --no-verify` |
| Working tree, including untracked files | `diffslice plan --uncommitted --no-verify` |
| Working tree, excluding untracked files | `diffslice plan --uncommitted --no-untracked --no-verify` |

> [!IMPORTANT]
> Verification can run repository scripts, compilers and custom commands with your permissions. A temporary worktree separates files but provides no security sandbox. Use `--no-verify` for static inspection of unfamiliar code. Check the file list before including untracked files.

### 2. Choose the review boundaries

In a trusted project, save **one** plan using the same source you picked in step 1. Keep plan and report files outside your repository. For static inspection, append `--no-verify` to your selected command.

| Input | Save your plan |
| --- | --- |
| Committed feature | `diffslice plan main..HEAD --strategy review --save-plan ../invoice.json` |
| Staged | `diffslice plan --staged --strategy review --save-plan ../invoice.json` |
| All working changes | `diffslice plan --uncommitted --strategy review --save-plan ../invoice.json` |
| Exclude new untracked files | `diffslice plan --uncommitted --no-untracked --strategy review --save-plan ../invoice.json` |

To compare strategies first, replace `--strategy review --save-plan ../invoice.json` with `--compare` in that row. Inspect the saved result.

```sh
diffslice explain --from-plan ../invoice.json --slice 1
diffslice report --from-plan ../invoice.json --format html --output ../invoice.html
```

| Strategy | Choose it when… |
| --- | --- |
| `balanced` (default) | You want to follow the project's natural layers. |
| `review` | You want review boundaries to follow `CODEOWNERS` where possible. |
| `compact` | You want to maintain fewer branches. |

`--compare` shows distinct static candidates. For PRs, add `--base-owners` to read trusted ownership rules from the base revision. Use `--owner-policy strict` to reject boundaries that would mix teams. The selected plan can change as checks run. Read the final boundaries in the HTML report before applying. You can reopen the report or run `explain --from-plan` offline.

<details>
<summary>Edit the plan in your terminal</summary>

```sh
diffslice plan main..HEAD -i --save-plan ../interactive.json
```

| Keys | Action |
| --- | --- |
| ↑ / ↓ · `j` / `k` | Select a slice, then a change within it |
| `[` / `]` | Move the change earlier or later |
| `m` · `s` · `r` | Merge with the next slice, split or rename |
| `v` | Check the current grouping again |
| Enter · `q` | Accept the plan or discard edits |

Moving changes invalidates the previous check. In `plan -i`, Enter only accepts the plan. To create branches directly from the editor, run `diffslice tui main..HEAD`, press `v` to check the grouping, Enter to preview the local changes and `y` to confirm.

</details>

### 3. Preview, then create local branches

Want to open PRs? Follow [the GitHub publishing path](docs/first-stack.md#open-a-github-stack) **before** creating branches with this prefix.

```sh
diffslice apply --from-plan ../invoice.json --prefix slice/invoice --dry-run
```

Check the branch names, parent order and verification results. When you are satisfied, run the write step.

```sh
diffslice apply --from-plan ../invoice.json --prefix slice/invoice --print-stack-md
diffslice stack status
```

View the local chain with `diffslice stack dashboard --prefix slice/invoice --base main`. Add `--github OWNER/REPO` to check remote PRs and spot mismatched tips or bases.

The default output is a local Git stack. Your feature branch stays in place. To create a single branch with one commit per slice, choose `--emit commits --branch invoice-series` instead. Neither local mode opens a pull request.

For staged or uncommitted inputs, compare the effective tree in the report with `git rev-parse "slice/invoice/03-api^{tree}"`, replacing the example with your last branch. For committed inputs, compare the feature tip with the actual last branch. For the unfiltered invoice example, `git diff --exit-code HEAD slice/invoice/03-api` should produce no diff and exit with code 0.

If verification is incomplete, configure a check for the affected code. For a deliberately static local stack, add `--no-verify` to **both** the preview and write commands. Static submission with `--submit` is blocked.

<details>
<summary>Customize a saved JSON plan</summary>

In a version 2 file, edit `report.slices[].custom_title` or move IDs between the `unit_ids` arrays. Each number indexes `analysis.unit_keys` in this plan. Keep every ID exactly once and obey dependency order. Leave the identity, tree IDs and evidence fields untouched.

Reports describe the recorded grouping. After changing boundaries, use `apply --from-plan ../invoice.json --dry-run` to validate the edit. Apply rebuilds the proposed trees and evaluates the checks again. A saved success cannot authorize a new write.

</details>

## Try a real diff

In a clone of this repository with both tags available, inspect the change between the first two releases. This example needs no account or remote write access.

```sh
git diff --shortstat v0.1.0..v0.2.0
diffslice plan v0.1.0..v0.2.0 --max-loc 800 --no-verify
git rev-parse "v0.2.0^{tree}"
```

**31 files · 5,513 insertions · 1,029 deletions.** Here are the six slices from a local 0.5.0 run, with file lists omitted.

```text
#  SLICE           LAYER     FILES  CHURN        RISK    STATUS
1  01-config       config        2  +70/-5       medium  STATIC
2  02-analysis     core         10  +2174/-378   high    STATIC
3  03-emit         core         15  +2165/-471   medium  STATIC
4  04-api          api           1  +379/-119    medium  STATIC
5  05-tests        tests         1  +586/-0      medium  STATIC
6  06-docs         docs          2  +119/-61     medium  STATIC

[ok] Lossless proof verified: tree(Slice_6) == tree(v0.2.0) (8078a24a2c99)
```

Notice the two large core slices. The 800-line budget is a target, and the planner can exceed it to keep related changes together. The final tree matched Git's `8078a24a2c99ea97e5e4541da86ac63106a4e0b6`. Every row says `STATIC` because we skipped compiler checks.

Remove `--no-verify` to see how Cargo affects the grouping. A function signature can change without introducing a new import. The compiler may be the first tool to discover that a caller must move with its definition. See the [benchmark methodology](BENCHMARKS.md) for the distinction between static and checked runs.

## Review fixes

Record your original branch before detaching. After absorbing a change run `diffslice recover` and follow the [return checklist](docs/recovery.md#returning-from-absorb) before switching away.

Suppose a reviewer asks for a rounding fix in layer 02. Start with a clean worktree. Use the **actual top branch** from the stack output, even when the fix belongs to an earlier layer.

```sh
git switch --detach slice/invoice/03-api
# Edit the calculation, then stage just the intended correction.
git add src/billing/tax.ts
diffslice absorb --prefix slice/invoice --staged --dry-run
```

Inspect which layer receives the change. If ownership is ambiguous or the fix only adds lines, assign the first hunk to layer 2 with `--assign 'src/billing/tax.ts#1=2'`. Repeat the same assignment in the preview and write commands. Both numbers start at 1.

```sh
diffslice absorb --prefix slice/invoice --staged
diffslice stack status
git status --short
```

`absorb` updates the stack refs. Your detached checkout and index can still show the edits. Compare them with the updated tip using `git diff --cached slice/invoice/03-api` before making another change. Before rewriting a stack, switch every worktree away from the generated branches.

| Next decision | Inspect first |
| --- | --- |
| Has the base moved? | `diffslice restack --prefix slice/invoice --onto main --dry-run` |
| Which managed branches are eligible for cleanup? | `diffslice clean --prefix slice/invoice --merged --base main --dry-run` |
| What did the last local operation change? | `diffslice stack history` |
| Which refs would be restored? | `diffslice undo --dry-run` |

Cleanup skips unmanaged branches, even if they share the prefix. Unmerged managed branches require an explicit `--include-unmerged <branch>` for each one. A local undo cannot retract remote pushes, pull requests or review comments.

> [!NOTE]
> DiffSlice keeps local stack records, operation history and retained commits for rollback under `refs/diffslice/`. A mirror push can publish those private refs. Push only the branches you intend to share.

## What the checks prove

| Question | Evidence | Limit |
| --- | --- | --- |
| Can I review this part first? | Imports, symbols, package relationships, migrations and explicit grouping rules inform the order. | A static graph can miss a runtime dependency. |
| Does the intermediate tree pass? | DiffSlice runs selected commands against cumulative trees in a temporary Git worktree. | A type check covers a different set of errors from a test suite. |
| Did I get all my changes back? | The final Git tree ID must equal the selected target tree ID. | Excluding paths changes the target. Commit IDs, messages and authors are separate from file content. |

A single line of Rust illustrates the distinction.

```rust
pub const GUIDE: &str = include_str!("../README.md");
```

If the code lands before the new README, the first layer fails to compile even when the final tree matches perfectly. Inspect the checks for **each** layer.

| Result | How to read it |
| --- | --- |
| `clean` | The selected checks passed for this tree. |
| `baseline` | Checks found no additional errors relative to the target. Existing errors remain. |
| `partial` | Coverage is incomplete. Find the missing check before relying on the result. |
| `static` | No check ran. The coverage field distinguishes `not_required` from missing coverage. |

The evidence also tells you whether checks were fresh, reused or skipped. Reuse is limited to eligible Rust checks for the same Git tree within the current run. Use `--cache off` to disable it.

```mermaid
flowchart LR
    A["Git snapshot"] --> B["Changes and dependencies"]
    B --> C["Ordered slices"]
    C --> D{"Selected checks"}
    D -- "New error" --> E["Move related changes or merge slices"]
    E --> C
    D -- "Pass or explicit static mode" --> F{"Final tree matches?"}
    F -- "Yes" --> G["Review plan"]
    F -- "No" --> H["Stop before branch updates"]
```

For an existing stack, substitute the actual refs from bottom to top. Use `--strict` when even pre-existing errors on the tip must fail the run.

```sh
diffslice verify main slice/invoice/01-types slice/invoice/02-core slice/invoice/03-api --strict
```

<details>
<summary>Language support, custom checks and project configuration</summary>

| Project | Examples of relationships | Checks when configured and available |
| --- | --- | --- |
| TypeScript and JavaScript | Imports, path aliases, workspace packages, re-exports | TypeScript compiler |
| Python | Relative imports, fixtures, Alembic and Django migrations | ty, Pyright, basedpyright, mypy or Ruff |
| Go | Packages, modules and test files | `go test -run=^$ ./...` to compile test packages |
| Rust | Modules, use paths and Cargo workspaces | `cargo check --all-targets` |
| Java and Kotlin | Packages and imports | Gradle or Maven |
| C# | Namespaces and project references | .NET build |
| Protobuf, Prisma and GraphQL | Schema and generated client relationships | Downstream checks or your own command |

Use a command that expresses what you want to prove. To run a Rust test suite for the planned layers, use `diffslice plan main..HEAD --verify-cmd "cargo test --locked"`. For large new files, try `--split-new-files` to allow splitting at declaration boundaries.

A repository can define [shared preferences](docs/configuration.md) in `.diffslice.toml`. This example keeps related protocol definitions together and defines a check for the billing service.

```toml
max_loc = 300
max_slices = 6
respect_codeowners = true
oracle_timeout_secs = 120

[[rules]]
name = "invoice-protocol"
paths = ["proto/invoice/**"]
layer = "types"
group_together = true

[[oracles]]
name = "billing-tests"
cwd = "services/billing"
path_prefixes = ["services/billing/"]
cmd = "cargo test --locked"
```

The line budget is a target. Circular dependencies, grouping rules or a failed check can keep a larger group together. To see why two files share a slice, run `diffslice explain main..HEAD --path src/billing/tax.ts` and inspect the neighboring changes. The saved plan records the final grouping after checks.

</details>

## Coding agents

An agent can propose a review order and explain the design trade-offs. DiffSlice handles the parts you can reproduce with Git and a compiler. The CLI runs locally in Rust and makes no LLM calls. A connected agent or a custom command may use its own external services.

```sh
diffslice init-skill --print
diffslice init-skill --target codex,claude
```

The first command previews the runbook. The second writes project skills. For an MCP client, configure **`diffslice`** as the executable with **`["mcp"]`** as its arguments, or generate editor configuration with `diffslice init-skill --target cursor,vscode`. Inspect existing files before replacing them.

**MCP approval flow**

1. Start `diffslice mcp` in the project. Planning defaults to static analysis. Enable checks only for a trusted repository by setting the server's `DIFFSLICE_MCP_TRUSTED_REPO` to its absolute root and sending `no_verify: false`.
2. Preview a write with `dry_run: true`. Read the proposed branches and show them to the user. For static `apply`, `restack` and `absorb`, include `no_verify: true` explicitly.
3. After approval, repeat the same operation in the same session with the returned `preview_id`, `dry_run: false` and `confirm: true`. Request a fresh preview if the input changes or the two-minute window expires.

A useful first request for an agent is *“Plan my staged changes, show the checks that ran and tell me what to read first. Wait for approval before creating branches.”*

## Continuous integration

The GitHub Action uses the pull request's base and head revisions. By default it writes a static plan to the job summary. Fork pull requests stay in this mode. For trusted same-repository pull requests, compiler checks and bot comments are separate opt-ins.

This example stays pinned to the published [v0.5.1 Action](https://github.com/marketplace/actions/diffslice-pr-stack-plan) until the 0.6 binaries ship. The Action supports Linux x86-64 and macOS x86-64 or arm64 with Bash and Python 3.11+. Commenting also needs `gh` and write permission.

```yaml
on: pull_request
permissions:
  contents: read
jobs:
  review:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
          persist-credentials: false
      - uses: byd3n1z/diffslice@v0.5.1
        with:
          no_verify: true
          post_comment: false
```

**0.6 Action preview** · For a same-repository stack, set `stack_prefix: slice/invoice` on the **0.6** Action with `pull-requests: read`. This adds a table of connected open PRs to the job summary. The option is disabled by default. See [dashboard permissions and behavior](docs/first-stack.md#github-actions-dashboard).

For an enforceable rule, run `diffslice check main..HEAD` in a trusted checkout. The command evaluates a fresh plan using the repository's `.diffslice.toml` policy. A failing rule returns exit code `2`.

```toml
[policy]
static_code = "fail"
mixed_owners = "warn"
oversized = "warn"
max_loc = 350
```

See the [Action inputs](action.yml) and [security model](SECURITY.md) before enabling additional permissions.

<details>
<summary>Automation, exit codes and remote providers</summary>

```sh
diffslice --json doctor
diffslice --json plan main..HEAD --no-verify
diffslice explain main..HEAD --format mermaid
```

| Exit | Meaning |
| --- | --- |
| `0` | Requested operation completed. Check the verification status before treating it as a successful build. |
| `2` | Verification or policy failure, empty diff, or invalid command usage |
| `3` | Final tree mismatch. Stop and inspect the target. |
| `4` | Git, environment, I/O or configuration failure |

| `apply --emit` | Result or required tool |
| --- | --- |
| `git-stack` / `commits` | Local branches / one local commit series |
| `gh-stack` / `glab-stack` | GitHub CLI stack support / GitLab CLI |
| `graphite` / `jj` | Graphite CLI tracking / Jujutsu import in a colocated repository |
| `gerrit` | Commit series with Change-Id trailers |
| `bitbucket` | Local stack and suggested PR commands |

Inspect `diffslice apply --help` and use `--dry-run` before selecting a provider. For supported providers, `--submit` authorizes a remote operation. A suggested command in the output is not a receipt for a successful push.

</details>

## Upgrading from 0.4

| If you used… | Before the first write in 0.5 |
| --- | --- |
| Saved plans | Keep the original JSON. Version 1 replay requires a single change unit per file, the same file mapping and identical intermediate trees. If reconstruction fails, regenerate from the original revisions and reapply your edits. |
| `--exclude` or `--no-untracked` | Review the selected paths. When a filter removes files, compare the raw target with the filtered target used for the final tree check. |
| Stack prefixes | Run `diffslice stack list`. A prefix alone cannot establish which branches belong to an old stack. |
| MCP | Update clients to preview writes, present the results for approval and return the single-use preview ID. |
| GitHub Action | Check the [Action inputs](action.yml). Verification and PR comments now require separate opt-ins. |

**Recover an existing stack.** An old `last-apply.json` can describe only part of the stack. DiffSlice ignores it for automatic discovery and undo. Inspect the actual branches, then supply every layer in direct parent order, starting at the bottom.

```sh
git branch --list "slice/invoice/*" -v
diffslice stack adopt --prefix slice/invoice slice/invoice/01-types slice/invoice/02-core slice/invoice/03-api --dry-run
```

If the order and tips match, repeat the adoption without `--dry-run` and check `diffslice stack status --prefix slice/invoice`. If a layer is missing or the history has diverged, preserve the branches and inspect their history before trying a rewrite.

## License

Choose either [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE).

[Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Benchmarks](BENCHMARKS.md) · [Changelog](CHANGELOG.md) · [Issues](https://github.com/byd3n1z/diffslice/issues)
