# DiffSlice project settings

Run `diffslice init --dry-run` to inspect defaults, `diffslice init` for prompts or `diffslice init --yes --strategy review --max-loc 250` for automation. Creation is exclusive. Edit an existing `.diffslice.toml` at the root of the checkout directly.

Settings start with the built-in defaults, then use the repository file and explicit CLI overrides. For example, `--max-loc 200` overrides a stored 350 for one run. Use `--no-verify` for static inspection. Only enable `--verify` or supply `--verify-cmd` in trusted projects. When replaying a saved plan, keep the original input and splitting options. If boundaries need to change, create a new plan.

## Planning

| Key | Default | Meaning |
| --- | --- | --- |
| `strategy` | `"balanced"` | Also accepts `"review"` and `"compact"`. |
| `max_loc`, `max_slices` | 350, 6 | Soft line budget and slice budget. Dependencies can keep large groups intact. |
| `max_moves_per_slice` | 3 | Limit convergence moves before coalescing. |
| `split_new_files` | false | Split eligible added files at declarations. |
| `colocate_tests` | false | Prefer tests alongside their source. |
| `respect_codeowners` | false | Prefer shared ownership. |
| `strict_owners` | false | Enforce ownership boundaries. Implies ownership grouping. |
| `base_owners` | false | Read ownership at the base revision. Useful for PRs. |
| `exclude_from_loc` | Common lockfiles, .pb.go and _gen.go | Replace the line-count exclusion list. Files remain in the target tree. |

## Verification and output

| Key | Default | Meaning |
| --- | --- | --- |
| `no_verify` | false | Disable automatic checks. Static results do not prove compilation. |
| `verify_cmd` | Automatic selection | Run a custom command in an isolated worktree. |
| `cache` | true | Allow eligible within-run verification reuse. |
| `jobs` | 4 | Parallel checks. Set 1 to run serially. |
| `oracle_timeout_secs` | 120 | Per invocation. Zero disables the timeout. |
| `python_checker` | Automatic | ty, pyright, basedpyright, mypy or ruff. |
| `python_roots`, `link_paths` | Empty lists | Import roots and additional local directories shared with checks. Shared writes can affect the source checkout. |
| `python_extra_cmd` | None | Additional Python check. |
| `branch_prefix` | `"slice"` | Prefix for stack branches. |
| `commit_style` | `"conventional"` | Also accepts `"slice"`. |
| `title_prefix` | None | Text before generated titles. |
| `signoff`, `gpg_sign` | false, Git setting | Add DCO trailer or override Git signing. |

## Team example

Set top-level keys before starting any TOML tables.

```toml
strategy = "review"
max_loc = 250
base_owners = true
jobs = 2

[[rules]]
name = "invoice-contract"
paths = ["proto/invoice/**"]
group_together = true
layer = "types"

[[codegen]]
source = "proto/invoice.proto"
outputs = ["generated/invoice.pb.go"]

[[oracles]]
name = "billing-check"
cmd = "cargo check --locked"
cwd = "services/billing"
path_prefixes = ["services/billing/"]

[policy]
static_code = "fail"
mixed_owners = "warn"
oversized = "warn"
max_loc = 250
required_oracles = ["billing-check"]
missing_oracle = "fail"
```

`rules`, `codegen` and `oracles` default to empty lists. Rule layers are config, migrations, types, core, api, tests and docs. Check definitions require a name and command. Optional filters are `languages` and `path_prefixes`. Omit `cwd` to use the worktree root.

The policy table controls `diffslice check`. The example shows the default enforcement levels. Each accepts off, warn or fail. The policy line limit defaults to 350 independently of the planning limit. Required checks default to an empty list. When listing required checks, keep missing_oracle set to warn or fail.

[First stack](first-stack.md) · [Recovery](recovery.md) · [README](../README.md)
