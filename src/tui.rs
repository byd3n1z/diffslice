use std::collections::{BTreeSet, HashMap};
use std::io;
use std::time::Duration;

use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};

use crate::analysis::codeowners::RiskLevel;
use crate::analysis::graph::DependencyGraph;
use crate::config::RuntimeConfig;
use crate::emit::{EmitMode, prepare_ref_updates};
use crate::engine::{validate, write_allowed};
use crate::error::Result;
use crate::git::diff::FileDiff;
use crate::git::{GitRepo, ResolvedRange};
use crate::oracle::Oracle;
use crate::planner::converge::{ConvergeRequest, ConvergenceReport, verify_fixed_plan};
use crate::planner::partition::{PlannedSlice, finalize_slices};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiMode {
    Browse,
    Rename,
    Confirm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiOutcome {
    Cancelled,
    PlanAccepted,
    ApplyConfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    Pending,
    Failed,
    Unavailable,
    Static,
    Partial,
    Baseline,
    Clean,
}

impl Check {
    fn label(self) -> &'static str {
        match self {
            Self::Pending => "UNCHECKED",
            Self::Failed => "FAILED",
            Self::Static | Self::Unavailable => "STATIC",
            Self::Partial => "PARTIAL",
            Self::Baseline => "BASELINE",
            Self::Clean => "CLEAN",
        }
    }
}

/// Interactive Ratatui state machine for reviewing, reordering, merging, splitting, renaming,
/// and live-verifying DiffSlice stacks while enforcing DAG dependency invariants.
pub struct TuiApp {
    pub slices: Vec<PlannedSlice>,
    pub selected_slice: usize,
    pub selected_unit_pos: usize,
    pub mode: TuiMode,
    pub rename_buf: String,
    pub status_message: String,
    pub outcome: Option<TuiOutcome>,
    revision: usize,
    checked: Option<(usize, Check)>,
    emit: Option<EmitMode>,
    allow_static: bool,
    prefix: String,
    review_scroll: u16,
    unit_paths: Vec<String>,
    unit_churns: Vec<(usize, usize)>,
    unit_predecessors: Vec<Vec<usize>>,
    unit_successors: Vec<Vec<usize>>,
    unit_diff_previews: Vec<String>,
    exclude_from_loc: Vec<String>,
}

impl TuiApp {
    pub fn new(
        dag: &DependencyGraph,
        file_diffs: &[FileDiff],
        slices: Vec<PlannedSlice>,
        exclude_from_loc: Vec<String>,
    ) -> Self {
        let unit_paths: Vec<String> = dag.units.iter().map(|u| u.path.clone()).collect();
        let unit_churns: Vec<(usize, usize)> = dag
            .units
            .iter()
            .map(|u| (u.added_lines, u.removed_lines))
            .collect();
        let unit_predecessors: Vec<Vec<usize>> =
            (0..dag.units.len()).map(|u| dag.predecessors(u)).collect();
        let unit_successors: Vec<Vec<usize>> =
            (0..dag.units.len()).map(|u| dag.successors(u)).collect();
        let unit_diff_previews: Vec<String> = dag
            .units
            .iter()
            .map(|u| build_unit_preview(&file_diffs[u.file_idx], u))
            .collect();

        Self {
            slices,
            selected_slice: 0,
            selected_unit_pos: 0,
            mode: TuiMode::Browse,
            rename_buf: String::new(),
            status_message: "Up/Down slice | j/k unit | [ ] move | m merge | s split | r rename"
                .into(),
            outcome: None,
            revision: 0,
            checked: None,
            emit: None,
            allow_static: false,
            prefix: String::new(),
            review_scroll: 0,
            unit_paths,
            unit_churns,
            unit_predecessors,
            unit_successors,
            unit_diff_previews,
            exclude_from_loc,
        }
    }

    fn check(&self) -> Check {
        self.checked
            .filter(|(revision, _)| *revision == self.revision)
            .map_or(Check::Pending, |(_, check)| check)
    }

    fn finish_check(&mut self, result: Result<ConvergenceReport>) {
        let report = match result {
            Ok(report)
                if report.lossless_verified
                    && report
                        .slices
                        .iter()
                        .map(|s| &s.unit_ids)
                        .eq(self.slices.iter().map(|s| &s.unit_ids)) =>
            {
                report
            }
            result => {
                self.checked = Some((self.revision, Check::Failed));
                self.status_message = match result {
                    Err(e) => format!("Verification failed: {e}"),
                    Ok(_) => "Rejected changed grouping or missing tree proof.".into(),
                };
                for slice in &mut self.slices {
                    slice.verified = false;
                    slice.tree_sha = None;
                }
                return;
            }
        };
        let allowed = write_allowed(&report, self.allow_static).is_ok();
        let state = if report.oracles_used.is_empty() {
            if allowed {
                Check::Static
            } else {
                Check::Unavailable
            }
        } else if !allowed {
            Check::Partial
        } else if report.baseline_preexisting_errors > 0
            || report.evidence.iter().any(|e| e.result == "baseline")
        {
            Check::Baseline
        } else {
            Check::Clean
        };
        self.checked = Some((self.revision, state));
        self.slices = report.slices;
        self.status_message = match state {
            Check::Unavailable => "STATIC: no checks ran. Set --verify-cmd to apply.".into(),
            Check::Static if self.allow_static => {
                "STATIC: compiler checks skipped by --no-verify.".into()
            }
            Check::Static => "STATIC: no checks required for these files.".into(),
            Check::Partial => "PARTIAL: missing checks. Cannot apply.".into(),
            _ => format!(
                "{}: {} run(s), {} reused, {} ms, {} existing error(s)",
                state.label(),
                report.oracle_runs,
                report.oracle_cache_hits,
                report.duration_ms,
                report.baseline_preexisting_errors
            ),
        };
    }

    fn can_apply(&self) -> bool {
        matches!(self.check(), Check::Clean | Check::Baseline | Check::Static)
    }

    fn decide(&mut self, key: KeyCode) {
        match (self.mode, key) {
            (_, KeyCode::Char('q')) => self.outcome = Some(TuiOutcome::Cancelled),
            (TuiMode::Confirm, KeyCode::Char('y')) if self.can_apply() => {
                self.outcome = Some(TuiOutcome::ApplyConfirmed);
            }
            (TuiMode::Confirm, KeyCode::Esc | KeyCode::Char('n')) => self.mode = TuiMode::Browse,
            (TuiMode::Confirm, KeyCode::Down) => {
                self.review_scroll = self
                    .review_scroll
                    .saturating_add(1)
                    .min(self.slices.len().saturating_sub(1) as u16);
            }
            (TuiMode::Confirm, KeyCode::Up) => {
                self.review_scroll = self.review_scroll.saturating_sub(1)
            }
            (TuiMode::Browse, KeyCode::Esc) => self.outcome = Some(TuiOutcome::Cancelled),
            (TuiMode::Browse, KeyCode::Enter) => {
                if self.check() == Check::Failed {
                    self.status_message = "Check failed. Press v to retry, or q to discard.".into();
                } else if self.emit.is_none() {
                    // The plan command revalidates the selection before serializing it.
                    self.outcome = Some(TuiOutcome::PlanAccepted);
                } else if self.can_apply() {
                    self.mode = TuiMode::Confirm;
                    self.review_scroll = 0;
                } else {
                    self.status_message =
                        "Cannot apply. Press v to check this revision first.".into();
                }
            }
            _ => {}
        }
    }

    pub fn current_unit_id(&self) -> Option<usize> {
        self.slices
            .get(self.selected_slice)
            .and_then(|s| s.unit_ids.get(self.selected_unit_pos))
            .copied()
    }

    /// Compute the valid DAG-preserving slice index bounds `[min_slice..=max_slice]` for `uid`.
    pub fn valid_slice_bounds(&self, uid: usize) -> (usize, usize) {
        let mut unit_to_slice: HashMap<usize, usize> = HashMap::new();
        for (si, s) in self.slices.iter().enumerate() {
            for &u in &s.unit_ids {
                unit_to_slice.insert(u, si);
            }
        }
        let min_s = self
            .unit_predecessors
            .get(uid)
            .into_iter()
            .flatten()
            .filter_map(|p| unit_to_slice.get(p).copied())
            .max()
            .unwrap_or(0);
        let max_s = self
            .unit_successors
            .get(uid)
            .into_iter()
            .flatten()
            .filter_map(|s| unit_to_slice.get(s).copied())
            .min()
            .unwrap_or(self.slices.len().saturating_sub(1));
        (min_s, max_s.max(min_s))
    }

    /// Move currently selected unit one slice earlier (`[`) if DAG dependencies permit.
    pub fn move_selected_unit_earlier(&mut self, dag: &DependencyGraph) -> bool {
        let Some(uid) = self.current_unit_id() else {
            return false;
        };
        if self.selected_slice == 0 {
            self.status_message = "Already in Slice #1.".to_string();
            return false;
        }
        let (min_s, _) = self.valid_slice_bounds(uid);
        let target = self.selected_slice - 1;
        if target < min_s {
            self.status_message = format!(
                "Cannot move `{}` earlier than Slice #{} due to upstream dependency.",
                self.unit_paths[uid],
                min_s + 1
            );
            return false;
        }
        self.relocate_unit(uid, self.selected_slice, target, dag);
        true
    }

    /// Move currently selected unit one slice later (`]`) if DAG dependencies permit.
    pub fn move_selected_unit_later(&mut self, dag: &DependencyGraph) -> bool {
        let Some(uid) = self.current_unit_id() else {
            return false;
        };
        if self.selected_slice + 1 >= self.slices.len() {
            self.status_message = "Already in the final slice.".to_string();
            return false;
        }
        let (_, max_s) = self.valid_slice_bounds(uid);
        let target = self.selected_slice + 1;
        if target > max_s {
            self.status_message = format!(
                "Cannot move `{}` later than Slice #{} because downstream units depend on it.",
                self.unit_paths[uid],
                max_s + 1
            );
            return false;
        }
        self.relocate_unit(uid, self.selected_slice, target, dag);
        true
    }

    // A surviving group keeps its title and body. A split keeps the label on
    // the left. Rebuilding every slice drops the old tree IDs and check flags.
    fn regroup(&mut self, dag: &DependencyGraph, groups: Vec<(Vec<usize>, Option<usize>)>) {
        let (raw, origins): (Vec<_>, Vec<_>) = groups
            .into_iter()
            .filter(|(ids, _)| !ids.is_empty())
            .unzip();
        let mut slices = finalize_slices(dag, raw, &self.exclude_from_loc);
        for (slice, source) in slices.iter_mut().zip(origins) {
            if let Some(i) = source {
                slice.custom_title = self.slices[i].custom_title.take();
                slice.custom_body = self.slices[i].custom_body.take();
            }
        }
        self.slices = slices;
        self.revision += 1;
        self.checked = None;
    }

    fn groups(&self) -> Vec<(Vec<usize>, Option<usize>)> {
        self.slices
            .iter()
            .enumerate()
            .map(|(i, s)| (s.unit_ids.clone(), Some(i)))
            .collect()
    }

    fn combine_messages(&mut self, from: usize, into: usize) {
        fn combine(target: &mut Option<String>, added: Option<String>, separator: &str) {
            let Some(text) = added else { return };
            match target {
                None => *target = Some(text),
                Some(old) if old != &text => {
                    old.push_str(separator);
                    old.push_str(&text);
                }
                _ => {}
            }
        }
        let title = self.slices[from].custom_title.take();
        let body = self.slices[from].custom_body.take();
        combine(&mut self.slices[into].custom_title, title, " / ");
        combine(&mut self.slices[into].custom_body, body, "\n\n");
    }

    fn relocate_unit(
        &mut self,
        uid: usize,
        from_slice: usize,
        to_slice: usize,
        dag: &DependencyGraph,
    ) {
        let mut groups = self.groups();
        groups[from_slice].0.retain(|&u| u != uid);
        groups[to_slice].0.push(uid);
        if groups[from_slice].0.is_empty() {
            self.combine_messages(from_slice, to_slice);
        }
        self.selected_slice =
            to_slice - usize::from(from_slice < to_slice && groups[from_slice].0.is_empty());
        self.regroup(dag, groups);
        self.selected_unit_pos = self.slices[self.selected_slice]
            .unit_ids
            .iter()
            .position(|&u| u == uid)
            .unwrap_or(0);
        self.status_message = format!(
            "Moved `{}` to Slice #{} (press `v` to re-verify).",
            self.unit_paths[uid],
            self.selected_slice + 1
        );
    }

    /// Merge the selected slice with the next slice (`m`).
    pub fn merge_with_next(&mut self, dag: &DependencyGraph) -> bool {
        if self.selected_slice + 1 >= self.slices.len() {
            self.status_message = "No next slice to merge.".to_string();
            return false;
        }
        let mut groups = self.groups();
        let next = groups.remove(self.selected_slice + 1);
        groups[self.selected_slice].0.extend(next.0);
        self.combine_messages(self.selected_slice + 1, self.selected_slice);
        self.regroup(dag, groups);
        self.selected_unit_pos = 0;
        self.status_message = format!(
            "Merged into Slice #{} ({} total slices; press `v` to verify).",
            self.selected_slice + 1,
            self.slices.len()
        );
        true
    }

    /// Split a multi-unit slice into two adjacent slices at `selected_unit_pos` (`s`), provided no
    /// backward DAG edge crosses from the right half into the left half.
    pub fn split_selected_slice(&mut self, dag: &DependencyGraph) -> bool {
        let Some(slice) = self.slices.get(self.selected_slice) else {
            return false;
        };
        if slice.unit_ids.len() < 2 {
            self.status_message = "Cannot split a 1-unit slice.".to_string();
            return false;
        }
        let split_at = self.selected_unit_pos.clamp(1, slice.unit_ids.len() - 1);
        let left: Vec<usize> = slice.unit_ids[..split_at].to_vec();
        let right: Vec<usize> = slice.unit_ids[split_at..].to_vec();
        let right_set: BTreeSet<usize> = right.iter().copied().collect();

        // Reject split if any unit in `left` depends on a unit in `right`.
        for &lu in &left {
            for pred in &self.unit_predecessors[lu] {
                if right_set.contains(pred) {
                    self.status_message = format!(
                        "Cannot split here: `{}` depends on `{}` in the second half.",
                        self.unit_paths[lu], self.unit_paths[*pred]
                    );
                    return false;
                }
            }
        }
        let mut groups = self.groups();
        groups[self.selected_slice].0 = left;
        groups.insert(self.selected_slice + 1, (right, None));
        self.regroup(dag, groups);
        self.selected_unit_pos = 0;
        self.status_message = format!(
            "Split Slice #{} into two slices ({} total; press `v` to verify).",
            self.selected_slice + 1,
            self.slices.len()
        );
        true
    }

    pub fn set_custom_title(&mut self, title: String) {
        if let Some(s) = self.slices.get_mut(self.selected_slice) {
            let trimmed = title.trim().to_string();
            s.custom_title = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            };
            self.status_message = format!("Updated Slice #{} title.", self.selected_slice + 1);
        }
    }

    fn branch(&self, mode: EmitMode, slice: &PlannedSlice) -> String {
        let prefix = self.prefix.trim_end_matches('/');
        match mode {
            EmitMode::Commits => format!("{prefix}/stacked"),
            EmitMode::Gerrit => format!("{prefix}/gerrit"),
            _ => format!("{prefix}/{}", slice.slug),
        }
    }

    fn preflight(&self, repo: &GitRepo, mode: EmitMode) -> Result<()> {
        let single = matches!(mode, EmitMode::Commits | EmitMode::Gerrit);
        let targets = self
            .slices
            .iter()
            .take(if single { 1 } else { self.slices.len() })
            .map(|s| (self.branch(mode, s), format!("dry-run-{:02}", s.index)))
            .collect::<Vec<_>>();
        let prefix = (!single).then(|| self.prefix.trim_end_matches('/'));
        prepare_ref_updates(repo, &targets, prefix, false, false)?;
        Ok(())
    }

    fn preview(&self, mode: EmitMode, slice: &PlannedSlice) -> String {
        format!(
            "#{}  {}  {}  {}",
            slice.index,
            self.branch(mode, slice),
            slice
                .tree_sha
                .as_deref()
                .unwrap_or("?")
                .chars()
                .take(10)
                .collect::<String>(),
            slice.custom_title.as_deref().unwrap_or(&slice.slug)
        )
    }

    pub fn render(&self, frame: &mut ratatui::Frame<'_>) {
        let root = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(5),
                Constraint::Length(3),
            ])
            .split(frame.area());

        let title_bar = Paragraph::new(Line::from(vec![
            Span::styled(
                " diffslice TUI ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                "  {} slice(s)  |  {} unit(s)  |  r{} {}",
                self.slices.len(),
                self.unit_paths.len(),
                self.revision,
                self.check().label(),
            )),
        ]))
        .block(Block::default().borders(Borders::ALL).title("Stack Studio"));
        frame.render_widget(title_bar, root[0]);

        if self.mode == TuiMode::Confirm
            && let Some(mode) = self.emit
        {
            let rows = self
                .slices
                .iter()
                .map(|s| Line::from(self.preview(mode, s)))
                .collect::<Vec<_>>();
            let review = Paragraph::new(rows).scroll((self.review_scroll, 0)).block(
                Block::default().borders(Borders::ALL).title(format!(
                    "Local refs · {mode:?} · {} · no push",
                    self.check().label()
                )),
            );
            frame.render_widget(review, root[1]);
            let footer = Paragraph::new("y apply locally | n back | Up/Down scroll | q discard")
                .block(Block::default().borders(Borders::ALL).title("Confirm"));
            frame.render_widget(footer, root[2]);
            return;
        }

        let body = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(34), Constraint::Percentage(66)])
            .split(root[1]);

        // Left pane: Slices
        let slice_items: Vec<ListItem<'_>> = self
            .slices
            .iter()
            .map(|s| {
                let badge = if s.verified && self.check() == Check::Clean {
                    "[OK]"
                } else {
                    "[..]"
                };
                let risk = match s.risk.as_ref().map(|r| r.level) {
                    Some(RiskLevel::High) => " HIGH",
                    Some(RiskLevel::Medium) => " MED",
                    _ => "",
                };
                let label = s.custom_title.as_deref().unwrap_or(&s.slug);
                ListItem::new(Line::from(format!(
                    "{badge} {}. {} (+{}/-{}{risk})",
                    s.index, label, s.added_lines, s.removed_lines
                )))
            })
            .collect();
        let mut slice_state = ListState::default();
        slice_state.select(Some(self.selected_slice));
        let slice_list = List::new(slice_items)
            .block(Block::default().borders(Borders::ALL).title("Slices"))
            .highlight_style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("> ");
        frame.render_stateful_widget(slice_list, body[0], &mut slice_state);

        // Right pane split vertically: Units in slice + Diff/Dependency Inspector
        let right = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
            .split(body[1]);

        let unit_items: Vec<ListItem<'_>> = self
            .slices
            .get(self.selected_slice)
            .map(|s| {
                s.unit_ids
                    .iter()
                    .map(|&uid| {
                        let (a, r) = self.unit_churns[uid];
                        let (lo, hi) = self.valid_slice_bounds(uid);
                        ListItem::new(format!(
                            "u{uid}: {} (+{a}/-{r})  [valid: S{}..S{}]",
                            self.unit_paths[uid],
                            lo + 1,
                            hi + 1
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut unit_state = ListState::default();
        if !unit_items.is_empty() {
            unit_state.select(Some(self.selected_unit_pos.min(unit_items.len() - 1)));
        }
        let unit_list = List::new(unit_items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Units in Selected Slice"),
            )
            .highlight_style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("* ");
        frame.render_stateful_widget(unit_list, right[0], &mut unit_state);

        let preview_text = self
            .current_unit_id()
            .and_then(|uid| self.unit_diff_previews.get(uid))
            .map(String::as_str)
            .unwrap_or("(no unit selected)");
        let preview = Paragraph::new(preview_text)
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Diff & Dependency Preview"),
            );
        frame.render_widget(preview, right[1]);

        let footer_text = if self.mode == TuiMode::Rename {
            format!(
                "Rename Slice #{} title: {}_",
                self.selected_slice + 1,
                self.rename_buf
            )
        } else {
            self.status_message.clone()
        };
        let actions = match (self.mode, self.emit) {
            (TuiMode::Rename, _) => "Enter save title | Esc cancel",
            (_, Some(_)) => "v verify | Enter review refs | q discard",
            _ => "v verify | Enter accept plan only | q discard",
        };
        let footer = Paragraph::new(footer_text)
            .block(Block::default().borders(Borders::ALL).title(actions));
        frame.render_widget(footer, root[2]);
    }
}

fn build_unit_preview(fd: &FileDiff, u: &crate::analysis::graph::ChangeUnit) -> String {
    let mut out = format!(
        "Path: {}  |  Layer: {}  |  +{}/-{} LOC\n",
        u.path,
        u.layer.slug(),
        u.added_lines,
        u.removed_lines
    );
    if !u.defined_symbols.is_empty() {
        let syms: Vec<&str> = u
            .defined_symbols
            .iter()
            .take(8)
            .map(String::as_str)
            .collect();
        out.push_str(&format!("Symbols: {}\n", syms.join(", ")));
    }
    out.push_str("---\n");
    if let Some(txt) = fd.new_text() {
        for line in txt.lines().take(24) {
            out.push_str(line);
            out.push('\n');
        }
    } else if fd.is_binary {
        out.push_str("(binary file)\n");
    } else {
        out.push_str("(deleted file)\n");
    }
    out
}

/// Always release raw mode, including failures during setup and drawing.
struct RestoreTerminal;

impl Drop for RestoreTerminal {
    fn drop(&mut self) {
        let _ = execute!(io::stderr(), LeaveAlternateScreen, Show);
        let _ = disable_raw_mode();
    }
}

/// Launch the interactive terminal session and return `(outcome, edited_slices)`.
/// With no emitter the editor only accepts a plan, never a write.
#[allow(clippy::too_many_arguments)]
pub fn run_interactive_tui(
    repo: &GitRepo,
    range: &ResolvedRange,
    file_diffs: &[FileDiff],
    dag: &DependencyGraph,
    initial_slices: Vec<PlannedSlice>,
    oracles: &[Box<dyn Oracle>],
    cfg: &RuntimeConfig,
    emit: Option<EmitMode>,
) -> Result<(TuiOutcome, Vec<PlannedSlice>)> {
    enable_raw_mode()?;
    let _restore = RestoreTerminal;
    let mut stderr = io::stderr();
    execute!(stderr, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stderr);
    let mut terminal = Terminal::new(backend)?;

    let mut app = TuiApp::new(
        dag,
        file_diffs,
        initial_slices,
        cfg.exclude_from_loc.clone(),
    );
    app.emit = emit;
    app.prefix = cfg.branch_prefix.clone();
    app.allow_static = cfg.no_verify;
    event_loop(
        &mut terminal,
        &mut app,
        repo,
        range,
        file_diffs,
        dag,
        oracles,
        cfg,
    )?;
    Ok((app.outcome.unwrap_or(TuiOutcome::Cancelled), app.slices))
}

#[allow(clippy::too_many_arguments)]
fn event_loop<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut TuiApp,
    repo: &GitRepo,
    range: &ResolvedRange,
    file_diffs: &[FileDiff],
    dag: &DependencyGraph,
    oracles: &[Box<dyn Oracle>],
    cfg: &RuntimeConfig,
) -> Result<()> {
    loop {
        terminal.draw(|f| app.render(f))?;

        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            app.outcome = Some(TuiOutcome::Cancelled);
            break;
        }

        if app.mode == TuiMode::Rename {
            match key.code {
                KeyCode::Esc => {
                    app.mode = TuiMode::Browse;
                    app.status_message = "Rename cancelled.".to_string();
                }
                KeyCode::Enter => {
                    let title = std::mem::take(&mut app.rename_buf);
                    app.set_custom_title(title);
                    app.mode = TuiMode::Browse;
                }
                KeyCode::Backspace => {
                    app.rename_buf.pop();
                }
                KeyCode::Char(c) if !c.is_control() => {
                    app.rename_buf.push(c);
                }
                _ => {}
            }
            continue;
        }

        if app.mode == TuiMode::Confirm
            || matches!(key.code, KeyCode::Char('q') | KeyCode::Esc | KeyCode::Enter)
        {
            if app.mode == TuiMode::Browse
                && key.code == KeyCode::Enter
                && app.can_apply()
                && let Some(mode) = app.emit
                && let Err(e) = app.preflight(repo, mode)
            {
                app.status_message = format!("Blocked: {e}");
                continue;
            }
            app.decide(key.code);
            if app.outcome.is_some() {
                break;
            }
            continue;
        }
        match key.code {
            KeyCode::Up => {
                if app.selected_slice > 0 {
                    app.selected_slice -= 1;
                    app.selected_unit_pos = 0;
                }
            }
            KeyCode::Down => {
                if app.selected_slice + 1 < app.slices.len() {
                    app.selected_slice += 1;
                    app.selected_unit_pos = 0;
                }
            }
            KeyCode::Char('k') => {
                if app.selected_unit_pos > 0 {
                    app.selected_unit_pos -= 1;
                }
            }
            KeyCode::Char('j') => {
                let len = app
                    .slices
                    .get(app.selected_slice)
                    .map(|s| s.unit_ids.len())
                    .unwrap_or(0);
                if app.selected_unit_pos + 1 < len {
                    app.selected_unit_pos += 1;
                }
            }
            KeyCode::Char('[') => {
                app.move_selected_unit_earlier(dag);
            }
            KeyCode::Char(']') => {
                app.move_selected_unit_later(dag);
            }
            KeyCode::Char('m') => {
                app.merge_with_next(dag);
            }
            KeyCode::Char('s') => {
                app.split_selected_slice(dag);
            }
            KeyCode::Char('r') => {
                app.rename_buf = app
                    .slices
                    .get(app.selected_slice)
                    .and_then(|s| s.custom_title.clone())
                    .unwrap_or_default();
                app.mode = TuiMode::Rename;
            }
            KeyCode::Char('v') => {
                app.status_message = "Checking the current grouping...".to_string();
                terminal.draw(|f| app.render(f))?;
                let result = validate(dag, &app.slices, cfg).and_then(|_| {
                    verify_fixed_plan(ConvergeRequest {
                        repo,
                        range,
                        file_diffs,
                        dag,
                        initial_slices: app.slices.clone(),
                        oracles,
                        notes: Vec::new(),
                        cfg,
                    })
                });
                app.finish_check(result);
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn fixture() -> (DependencyGraph, TuiApp) {
        use crate::analysis::ast::Language;
        use crate::analysis::graph::{ChangeUnit, EdgeKind, Layer};
        use petgraph::graph::DiGraph;

        let u0 = ChangeUnit {
            id: 0,
            file_idx: 0,
            path: "src/types.ts".into(),
            language: Language::TypeScript,
            layer: Layer::Types,
            hunk_indices: vec![],
            added_block_indices: vec![],
            uses_import_ledger: false,
            added_lines: 5,
            removed_lines: 0,
            defined_symbols: BTreeSet::new(),
            is_delete: false,
        };
        let u1 = ChangeUnit {
            id: 1,
            file_idx: 1,
            path: "src/core.ts".into(),
            language: Language::TypeScript,
            layer: Layer::Core,
            hunk_indices: vec![],
            added_block_indices: vec![],
            uses_import_ledger: false,
            added_lines: 6,
            removed_lines: 0,
            defined_symbols: BTreeSet::new(),
            is_delete: false,
        };
        let mut g = DiGraph::new();
        let n0 = g.add_node(0);
        let n1 = g.add_node(1);
        g.add_edge(n0, n1, EdgeKind::Import);

        let dag = DependencyGraph {
            units: vec![u0, u1],
            analyses: vec![],
            old_analyses: vec![],
            graph: g,
            node_map: vec![n0, n1],
            edge_reasons: Default::default(),
            edge_count: 1,
            detected_languages: BTreeSet::new(),
            codeowners: Default::default(),
            warnings: Vec::new(),
        };
        let dummy_diff = |p: &str| FileDiff {
            path: p.into(),
            status: crate::git::diff::FileStatus::Added,
            old_mode: "000000".into(),
            new_mode: "100644".into(),
            old_sha: "0".repeat(40),
            new_sha: "1".repeat(40),
            old_bytes: None,
            new_bytes: Some(b"export const x = 1;\n".to_vec()),
            is_binary: false,
            is_gitlink: false,
            hunks: vec![],
            added_lines: 1,
            removed_lines: 0,
        };
        let fds = vec![dummy_diff("src/types.ts"), dummy_diff("src/core.ts")];
        let slices = finalize_slices(&dag, vec![vec![0], vec![1]], &[]);

        let app = TuiApp::new(&dag, &fds, slices, vec![]);
        (dag, app)
    }

    fn result(app: &TuiApp, label: &str) -> ConvergenceReport {
        let mut slices = app.slices.clone();
        let mut evidence = Vec::new();
        for s in &mut slices {
            s.verified = label == "clean";
            s.tree_sha = Some(format!("{:040x}", s.index));
            evidence.push(serde_json::json!({
                "index":s.index, "tree_sha":s.tree_sha, "result":label,
                "coverage":if label == "clean" {"full"} else {"none"},
                "execution":"fresh", "checks":["fixture"], "uncovered_paths":[]
            }));
        }
        serde_json::from_value(serde_json::json!({
            "slices":slices, "evidence":evidence, "lossless_verified":true,
            "oracles_used":if label == "static" { vec![] } else { vec!["fixture"] },
            "oracle_runs": if label == "static" { 0 } else { 2 },
            "notes":[], "events":[],
            "baseline_preexisting_errors":0, "duration_ms":10,
            "target_tree_sha": slices.last().unwrap().tree_sha
        }))
        .unwrap()
    }

    fn screen(app: &TuiApp) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn title_and_verification_are_distinct_from_grouping_edits() {
        let (dag, mut app) = fixture();
        app.emit = Some(EmitMode::GitStack);
        app.set_custom_title("Keep title".into());
        app.finish_check(Ok(result(&app, "clean")));
        assert!(screen(&app).contains("Keep title"));
        assert!(app.can_apply());
        app.set_custom_title("New title".into());
        assert!(app.can_apply());
        app.selected_slice = 1;
        assert!(app.move_selected_unit_earlier(&dag));
        assert_eq!(app.revision, 1);
        assert_eq!(app.slices[0].custom_title.as_deref(), Some("New title"));
        assert!(!app.slices[0].verified);
        assert!(app.slices[0].tree_sha.is_none());
        app.decide(KeyCode::Enter);
        assert_eq!(app.outcome, None);
        assert_eq!(app.mode, TuiMode::Browse);
        assert!(app.split_selected_slice(&dag));
        assert_eq!(app.slices[0].custom_title.as_deref(), Some("New title"));
        assert!(app.merge_with_next(&dag));
        assert_eq!(app.slices[0].custom_title.as_deref(), Some("New title"));
    }

    #[test]
    fn explicit_review_required_after_static_or_failed_checks() {
        let (_, mut app) = fixture();
        app.emit = Some(EmitMode::GitStack);
        app.prefix = "review/billing".into();
        app.finish_check(Ok(result(&app, "clean")));
        app.finish_check(Err(crate::error::DiffSliceError::Oracle("test".into())));
        assert!(screen(&app).contains("FAILED"));
        app.decide(KeyCode::Enter);
        app.decide(KeyCode::Char('y'));
        assert_eq!(app.outcome, None);
        assert!(
            app.slices
                .iter()
                .all(|s| !s.verified && s.tree_sha.is_none())
        );
        app.finish_check(Ok(result(&app, "partial")));
        assert!(!app.can_apply());
        app.finish_check(Ok(result(&app, "static")));
        assert!(screen(&app).contains("STATIC"));
        assert!(!app.can_apply());
        app.allow_static = true;
        app.finish_check(Ok(result(&app, "static")));
        app.decide(KeyCode::Enter);
        assert_eq!(app.outcome, None);
        assert!(screen(&app).contains("review/billing/01-"));
        app.decide(KeyCode::Char('n'));
        assert_eq!(app.mode, TuiMode::Browse);
        app.decide(KeyCode::Enter);
        app.decide(KeyCode::Char('y'));
        assert_eq!(app.outcome, Some(TuiOutcome::ApplyConfirmed));
    }

    #[test]
    fn plan_acceptance_and_discard_are_distinct() {
        let (_, mut app) = fixture();
        app.decide(KeyCode::Enter);
        assert_eq!(app.outcome, Some(TuiOutcome::PlanAccepted));
        for mode in [None, Some(EmitMode::Commits)] {
            let (_, mut app) = fixture();
            app.emit = mode;
            app.finish_check(Ok(result(&app, "clean")));
            if mode.is_some() {
                app.decide(KeyCode::Enter);
                assert_eq!(app.mode, TuiMode::Confirm);
            }
            app.decide(KeyCode::Char('q'));
            assert_eq!(app.outcome, Some(TuiOutcome::Cancelled));
        }
    }

    #[test]
    fn tui_renders_and_enforces_dag_bounds_headlessly() {
        let (dag, mut app) = fixture();
        // Moving u1 (Slice #2) earlier into Slice #1 is allowed (u0 is in Slice #1).
        app.selected_slice = 1;
        assert!(app.move_selected_unit_earlier(&dag));
        assert_eq!(app.slices.len(), 1);

        // Splitting back into 2 slices succeeds!
        app.selected_slice = 0;
        app.selected_unit_pos = 1;
        assert!(app.split_selected_slice(&dag));
        assert_eq!(app.slices.len(), 2);

        // Moving u0 (Slice #1) later into Slice #2 is allowed (u1 is in Slice #2), merging them;
        // first test rendering cleanly onto TestBackend!
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buf = terminal.backend().buffer();
        let screen: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(screen.contains("diffslice TUI"));
        assert!(screen.contains("src/types.ts"));
    }
}
