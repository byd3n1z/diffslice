use serde::{Deserialize, Serialize};
use std::process::Command;

use crate::analysis::graph::DependencyGraph;
use crate::emit::commits::emit_commits_mode;
use crate::emit::git_stack::emit_git_stack;
use crate::emit::{EmitMode, EmitOptions, EmitResult, shell_quote, strip_remote_prefix};
use crate::error::{DiffSliceError, Result};
use crate::git::{GitRepo, ResolvedRange};
use crate::planner::partition::PlannedSlice;

/// Probe the installed version and just the subcommands requested by this run.
/// Provider CLIs and their extensions can ship independently.
pub(super) fn require_tool(repo: &GitRepo, tool: &str, commands: &[&[&str]]) -> Result<()> {
    let probe = |args: &[&str]| {
        Command::new(tool)
            .current_dir(&repo.root)
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("GH_NO_EXTENSION_UPDATE_NOTIFIER", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .is_ok_and(|result| result.status.success())
    };
    if !probe(&["--version"]) {
        return Err(DiffSliceError::Environment(format!(
            "Failed to run `{tool} --version`. Install a supported version on PATH or use --emit git-stack."
        )));
    }
    for command in commands {
        let mut args = command.to_vec();
        args.push("--help");
        if !probe(&args) {
            return Err(DiffSliceError::Environment(format!(
                "Installed {tool} does not support `{tool} {}`. Check its version and extensions or use --emit git-stack.",
                command.join(" ")
            )));
        }
    }
    Ok(())
}

/// Local branch writes are handled by the stack transaction before these steps.
/// Suggestions are never invoked. Command arguments remain separate until display.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    LocalTool,
    Remote,
    Suggestion,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishStep {
    pub action: Action,
    pub program: String,
    pub args: Vec<String>,
    pub executed: bool,
}

impl PublishStep {
    fn display(&self) -> String {
        std::iter::once(self.program.as_str())
            .chain(self.args.iter().map(String::as_str))
            .map(shell_quote)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PublishPlan {
    pub local_branches: Vec<String>,
    pub steps: Vec<PublishStep>,
}

impl PublishPlan {
    fn push(&mut self, action: Action, program: &str, args: &[&str]) {
        self.steps.push(PublishStep {
            action,
            program: program.into(),
            args: args.iter().map(|s| (*s).to_string()).collect(),
            executed: false,
        });
    }

    pub(super) fn build(res: &EmitResult, range: &ResolvedRange, open: bool) -> Self {
        let base = strip_remote_prefix(&range.base_label);
        let mut plan = Self::default();
        let mut branches = Vec::new();
        for layer in &res.layers {
            if let Some(br) = layer.branch.as_deref()
                && !branches.contains(&br)
            {
                plan.local_branches.push(br.to_string());
                branches.push(br);
            }
        }
        if branches.is_empty() {
            return plan;
        }
        match res.mode {
            EmitMode::GhStack => {
                let mut init = vec!["stack", "init"];
                init.extend(&branches);
                plan.push(Action::LocalTool, "gh", &init);
                let mut submit = vec!["stack", "submit", "--auto"];
                if open {
                    submit.push("--open");
                }
                plan.push(Action::Remote, "gh", &submit);
            }
            EmitMode::GlabStack | EmitMode::Bitbucket => {
                // The final commit IDs do not exist at preview time. Use only stable
                // branch names and tree IDs in the merge request description.
                let mut navigation = String::from("### Stack\n\n");
                for layer in &res.layers {
                    if let Some(branch) = &layer.branch {
                        navigation.push_str(&format!(
                            "{}. `{}` (tree `{}`)\n",
                            layer.index, branch, layer.tree_sha
                        ));
                    }
                }
                let action = if res.mode == EmitMode::Bitbucket {
                    Action::Suggestion
                } else {
                    Action::Remote
                };
                let mut push = vec!["push", "-u", "origin"];
                push.extend(&branches);
                plan.push(action, "git", &push);
                for layer in &res.layers {
                    let Some(br) = layer.branch.as_deref() else {
                        continue;
                    };
                    let parent = if layer.index == 1 {
                        &base
                    } else {
                        &layer.parent_ref
                    };
                    if res.mode == EmitMode::GlabStack {
                        let mut args = vec![
                            "mr",
                            "create",
                            "--yes",
                            "--source-branch",
                            br,
                            "--target-branch",
                            parent,
                            "--title",
                            &layer.title,
                            "--description",
                            &navigation,
                        ];
                        if !open {
                            args.push("--draft")
                        }
                        plan.push(Action::Remote, "glab", &args);
                    } else {
                        plan.push(
                            Action::Suggestion,
                            "bkt",
                            &[
                                "pr",
                                "create",
                                "--source",
                                br,
                                "--destination",
                                parent,
                                "--title",
                                &layer.title,
                            ],
                        );
                    }
                }
            }
            EmitMode::Graphite => {
                for layer in &res.layers {
                    let Some(br) = layer.branch.as_deref() else {
                        continue;
                    };
                    let parent = if layer.index == 1 {
                        &base
                    } else {
                        &layer.parent_ref
                    };
                    plan.push(
                        Action::LocalTool,
                        "gt",
                        &[
                            "track",
                            "--branch",
                            br,
                            "--parent",
                            parent,
                            "--no-interactive",
                        ],
                    );
                }
                let ready = if open { "--publish" } else { "--draft" };
                plan.push(
                    Action::Remote,
                    "gt",
                    &["submit", "--stack", ready, "--no-interactive"],
                );
            }
            EmitMode::Jj => {
                plan.push(Action::LocalTool, "jj", &["git", "import"]);
                plan.push(Action::Suggestion, "jj", &["log", "-r", "bookmarks()"]);
            }
            EmitMode::Gerrit => {
                plan.push(
                    Action::Remote,
                    "git",
                    &[
                        "push",
                        "origin",
                        &format!("{}:refs/for/{base}", branches[0]),
                    ],
                );
            }
            _ => {}
        }
        plan
    }

    fn execute(
        &mut self,
        opts: &EmitOptions,
        mut run: impl FnMut(&PublishStep) -> Result<()>,
    ) -> Result<()> {
        if opts.dry_run {
            return Ok(());
        }
        for (index, step) in self.steps.iter_mut().enumerate() {
            match step.action {
                Action::Suggestion => continue,
                Action::Remote if !opts.submit => continue,
                _ => {}
            }
            run(step).map_err(|e|DiffSliceError::Environment(format!(
                "step {} ({}) failed: {e}. Local refs already exist. Inspect the provider before retrying. Undo only affects local refs.",index+1,step.program)))?;
            step.executed = true;
        }
        Ok(())
    }

    pub(super) fn finish(
        repo: &GitRepo,
        range: &ResolvedRange,
        opts: &EmitOptions,
        mut res: EmitResult,
    ) -> Result<EmitResult> {
        let mut plan = Self::build(&res, range, opts.open_ready);
        plan.execute(opts, |step| {
            let out = Command::new(&step.program)
                .current_dir(&repo.root)
                .args(&step.args)
                .env("GH_PROMPT_DISABLED", "1")
                .env("GH_NO_UPDATE_NOTIFIER", "1")
                .env("GH_NO_EXTENSION_UPDATE_NOTIFIER", "1")
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()?;
            if !out.status.success() {
                // Do not echo credentials, arbitrary command arguments or provider stderr.
                return Err(DiffSliceError::Environment(format!(
                    "process exited with {}",
                    out.status
                )));
            }
            Ok(())
        })?;
        res.next_steps = plan
            .steps
            .iter()
            .filter(|s| !s.executed)
            .map(PublishStep::display)
            .collect();
        res.publication = Some(plan);
        Ok(res)
    }
}

pub fn emit_graphite(
    repo: &GitRepo,
    range: &ResolvedRange,
    dag: Option<&DependencyGraph>,
    slices: &[PlannedSlice],
    opts: &EmitOptions,
) -> Result<EmitResult> {
    if !opts.dry_run {
        let mut commands = vec![&["track"][..]];
        if opts.submit {
            commands.push(&["submit"]);
        }
        require_tool(repo, "gt", &commands)?;
    }
    PublishPlan::finish(
        repo,
        range,
        opts,
        emit_git_stack(repo, range, dag, slices, opts, EmitMode::Graphite)?,
    )
}

pub fn emit_jj(
    repo: &GitRepo,
    range: &ResolvedRange,
    dag: Option<&DependencyGraph>,
    slices: &[PlannedSlice],
    opts: &EmitOptions,
) -> Result<EmitResult> {
    if !opts.dry_run {
        if !repo.root.join(".jj").is_dir() {
            return Err(DiffSliceError::Environment(
                "Jujutsu (jj) requires a colocated .jj directory".into(),
            ));
        }
        require_tool(repo, "jj", &[&["git", "import"]])?;
    }
    PublishPlan::finish(
        repo,
        range,
        opts,
        emit_git_stack(repo, range, dag, slices, opts, EmitMode::Jj)?,
    )
}

pub fn emit_bitbucket(
    repo: &GitRepo,
    range: &ResolvedRange,
    dag: Option<&DependencyGraph>,
    slices: &[PlannedSlice],
    opts: &EmitOptions,
) -> Result<EmitResult> {
    let mut res = emit_git_stack(repo, range, dag, slices, opts, EmitMode::Bitbucket)?;
    res.warnings
        .push("Bitbucket steps are suggestions only. No push or PR creation was performed.".into());
    PublishPlan::finish(repo, range, opts, res)
}

/// Keep the identity tied to the stack and layer rather than the current base commit.
/// All messages (including edited bodies) go through the rich formatter once with full options.
pub fn emit_gerrit(
    repo: &GitRepo,
    range: &ResolvedRange,
    dag: Option<&DependencyGraph>,
    slices: &[PlannedSlice],
    branch_name: &str,
    opts: &EmitOptions,
) -> Result<EmitResult> {
    let stack = crate::stack::identity(repo, branch_name, EmitMode::Gerrit, &range.base_commit)?;
    let mut prepared = slices.to_vec();
    for (i, sl) in prepared.iter_mut().enumerate() {
        let message = crate::emit::narrative::build_rich_commit_message(
            repo,
            dag,
            slices,
            i,
            &range.base_label,
            opts,
        );
        let (title, body) = message.split_once('\n').unwrap_or((&message, ""));
        sl.custom_title = Some(title.trim().to_string());
        let mut body = body.trim().to_string();
        let ids: Vec<_> = body
            .lines()
            .filter_map(|l| l.strip_prefix("Change-Id:"))
            .map(str::trim)
            .collect();
        if ids.len() > 1
            || ids.iter().any(|s| {
                s.len() != 41
                    || !s.starts_with('I')
                    || !s.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
            })
        {
            return Err(DiffSliceError::Config(
                "expected a single valid Gerrit Change-Id trailer".into(),
            ));
        }
        if ids.is_empty() {
            let id = deterministic_gerrit_change_id(&stack, sl.index, &sl.slug);
            if !body.is_empty() {
                body.push('\n');
                if !opts.signoff && opts.trailers.is_empty() {
                    body.push('\n')
                }
            }
            body.push_str(&format!("Change-Id: {id}"));
        }
        sl.custom_body = Some(body);
    }
    let mut plain = opts.clone();
    plain.signoff = false;
    plain.trailers.clear();
    plain.title_prefix = None;
    let res = emit_commits_mode(
        repo,
        range,
        dag,
        &prepared,
        branch_name,
        &plain,
        EmitMode::Gerrit,
    )?;
    PublishPlan::finish(repo, range, opts, res)
}
/// Compute a deterministic, Gerrit-compliant `I<40-hex>` Change-Id from stable stack identity.
pub fn deterministic_gerrit_change_id(stack_id: &str, slice_index: usize, slug: &str) -> String {
    let seed = format!("diffslice-gerrit-v1:{stack_id}:{slice_index}:{slug}");
    let mut state = [
        0x6a09e667f3bcc908u64,
        0xbb67ae8584caa73bu64,
        0x3c6ef372fe94f82bu64,
    ];
    for (idx, &b) in seed.as_bytes().iter().enumerate() {
        let lane = idx % 3;
        state[lane] ^= u64::from(b).wrapping_mul(0x9e3779b97f4a7c15);
        state[lane] = state[lane].rotate_left(13).wrapping_mul(0x100000001b3);
        state[(lane + 1) % 3] = state[(lane + 1) % 3].wrapping_add(state[lane]);
    }
    let hex = format!("{:016x}{:016x}{:016x}", state[0], state[1], state[2]);
    format!("I{}", &hex[..40])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_actions_share_preview_order_and_never_submit_implicitly() {
        let range: ResolvedRange = serde_json::from_value(serde_json::json!({
            "base_commit":"abc","base_tree":"base","target_tree":"tree",
            "base_label":"origin/main","target_label":"feature",
            "is_uncommitted":false,"is_staged":false
        }))
        .unwrap();
        let layer = crate::emit::EmittedLayer {
            index: 1,
            slug: "01-core".into(),
            branch: Some("slice/01-core".into()),
            commit_sha: "abc".into(),
            tree_sha: "tree".into(),
            parent_ref: "main".into(),
            title: "don't split this argument".into(),
        };
        for (mode, expected) in [
            (EmitMode::GhStack, vec!["gh stack init", "gh stack submit"]),
            (EmitMode::GlabStack, vec!["git push", "glab mr create"]),
            (EmitMode::Graphite, vec!["gt track", "gt submit"]),
            (EmitMode::Gerrit, vec!["git push"]),
            (EmitMode::Jj, vec!["jj git import"]),
            (EmitMode::Bitbucket, vec![]),
        ] {
            let result = EmitResult {
                mode,
                dry_run: true,
                layers: vec![layer.clone()],
                stack_markdown: "test".into(),
                warnings: vec![],
                next_steps: vec![],
                pruned_branches: vec![],
                publication: None,
                ref_plan: vec![],
            };
            let mut opts = EmitOptions {
                prefix: "slice".into(),
                branch: None,
                dry_run: true,
                force: false,
                prune_prefix: false,
                submit: true,
                open_ready: false,
                commit_style: Default::default(),
                title_prefix: None,
                signoff: false,
                gpg_sign: None,
                trailers: vec![],
            };
            let mut plan = PublishPlan::build(&result, &range, false);
            plan.execute(&opts, |_| panic!("no external calls in preview"))
                .unwrap();
            let mut local = plan.clone();
            opts.dry_run = false;
            opts.submit = false;
            local
                .execute(&opts, |step| {
                    assert_eq!(step.action, Action::LocalTool);
                    Ok(())
                })
                .unwrap();
            opts.submit = true;
            let mut recorded = Vec::new();
            plan.execute(&opts, |step| {
                recorded.push(step.display());
                Ok(())
            })
            .unwrap();
            assert_eq!(recorded.len(), expected.len());
            for (actual, command) in recorded.iter().zip(expected) {
                assert!(actual.starts_with(command), "{actual}")
            }
            assert_eq!(
                recorded,
                plan.steps
                    .iter()
                    .filter(|s| s.action != Action::Suggestion)
                    .map(PublishStep::display)
                    .collect::<Vec<_>>()
            );
            if mode == EmitMode::GlabStack {
                let args = &plan.steps[1].args;
                assert!(args.contains(&layer.title));
                assert!(args.contains(&"--draft".to_string()));
                assert!(args.contains(&"main".to_string()));
            }
        }
    }

    #[test]
    fn gerrit_change_id_is_41_chars_hex_and_deterministic() {
        let a = deterministic_gerrit_change_id("abc123", 1, "01-types");
        let b = deterministic_gerrit_change_id("abc123", 1, "01-types");
        let c = deterministic_gerrit_change_id("abc123", 2, "02-core");
        let other_stack = deterministic_gerrit_change_id("xyz456", 1, "01-types");
        assert_ne!(a, other_stack);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 41);
        assert!(a.starts_with('I'));
        assert!(a[1..].chars().all(|ch| ch.is_ascii_hexdigit()));
    }
}
