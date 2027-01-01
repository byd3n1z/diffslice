use std::collections::{BTreeSet, HashMap};
use std::io;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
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
use crate::error::Result;
use crate::git::diff::FileDiff;
use crate::git::{GitRepo, ResolvedRange};
use crate::oracle::Oracle;
use crate::planner::converge::{ConvergeRequest, converge_and_verify};
use crate::planner::partition::{PlannedSlice, finalize_slices};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiMode {
    Browse,
    Rename,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiOutcome {
    Cancelled,
    ApplyConfirmed,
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
            status_message:
                "Keys: Up/Down slice | j/k unit | [ / ] move unit | m merge | s split | r rename | v verify | Enter apply | q quit"
                    .to_string(),
            outcome: None,
            unit_paths,
            unit_churns,
            unit_predecessors,
            unit_successors,
            unit_diff_previews,
            exclude_from_loc,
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

    fn relocate_unit(
        &mut self,
        uid: usize,
        from_slice: usize,
        to_slice: usize,
        dag: &DependencyGraph,
    ) {
        let custom_titles: Vec<Option<String>> =
            self.slices.iter().map(|s| s.custom_title.clone()).collect();
        let mut raw: Vec<Vec<usize>> = self.slices.iter().map(|s| s.unit_ids.clone()).collect();
        raw[from_slice].retain(|&u| u != uid);
        raw[to_slice].push(uid);

        let mut kept_titles = Vec::new();
        let mut non_empty = Vec::new();
        for (i, units) in raw.into_iter().enumerate() {
            if !units.is_empty() {
                non_empty.push(units);
                kept_titles.push(custom_titles[i].clone());
            }
        }
        self.slices = finalize_slices(dag, non_empty, &self.exclude_from_loc);
        for (s, ct) in self.slices.iter_mut().zip(kept_titles) {
            s.custom_title = ct;
            s.verified = false;
        }
        self.selected_slice = to_slice.min(self.slices.len().saturating_sub(1));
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
        let mut raw: Vec<Vec<usize>> = self.slices.iter().map(|s| s.unit_ids.clone()).collect();
        let next = raw.remove(self.selected_slice + 1);
        raw[self.selected_slice].extend(next);
        self.slices = finalize_slices(dag, raw, &self.exclude_from_loc);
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
        let left_set: BTreeSet<usize> = left.iter().copied().collect();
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
        let _ = left_set;

        let mut raw: Vec<Vec<usize>> = self.slices.iter().map(|s| s.unit_ids.clone()).collect();
        raw[self.selected_slice] = left;
        raw.insert(self.selected_slice + 1, right);
        self.slices = finalize_slices(dag, raw, &self.exclude_from_loc);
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

    pub fn render(&self, frame: &mut ratatui::Frame<'_>) {
        let root = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(10),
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
                "  {} slice(s)  |  {} unit(s)",
                self.slices.len(),
                self.unit_paths.len()
            )),
        ]))
        .block(Block::default().borders(Borders::ALL).title("Stack Studio"));
        frame.render_widget(title_bar, root[0]);

        let body = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(34), Constraint::Percentage(66)])
            .split(root[1]);

        // Left pane: Slices
        let slice_items: Vec<ListItem<'_>> = self
            .slices
            .iter()
            .map(|s| {
                let badge = if s.verified { "[OK]" } else { "[..]" };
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
        let footer = Paragraph::new(footer_text)
            .block(Block::default().borders(Borders::ALL).title("Status"));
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

/// Launch the interactive terminal session and return `(outcome, edited_slices)`.
#[allow(clippy::too_many_arguments)]
pub fn run_interactive_tui(
    repo: &GitRepo,
    range: &ResolvedRange,
    file_diffs: &[FileDiff],
    dag: &DependencyGraph,
    initial_slices: Vec<PlannedSlice>,
    oracles: &[Box<dyn Oracle>],
    cfg: &RuntimeConfig,
) -> Result<(TuiOutcome, Vec<PlannedSlice>)> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = TuiApp::new(
        dag,
        file_diffs,
        initial_slices,
        cfg.exclude_from_loc.clone(),
    );
    let run_res = event_loop(
        &mut terminal,
        &mut app,
        repo,
        range,
        file_diffs,
        dag,
        oracles,
        cfg,
    );

    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();

    run_res?;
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
                KeyCode::Char(c) => {
                    app.rename_buf.push(c);
                }
                _ => {}
            }
            continue;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                app.outcome = Some(TuiOutcome::Cancelled);
                break;
            }
            KeyCode::Enter => {
                app.outcome = Some(TuiOutcome::ApplyConfirmed);
                break;
            }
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
                app.status_message = "Running compiler-oracle verification...".to_string();
                terminal.draw(|f| app.render(f))?;
                match converge_and_verify(ConvergeRequest {
                    repo,
                    range,
                    file_diffs,
                    dag,
                    initial_slices: app.slices.clone(),
                    oracles,
                    notes: Vec::new(),
                    cfg,
                }) {
                    Ok(rep) => {
                        app.slices = rep.slices;
                        app.selected_slice =
                            app.selected_slice.min(app.slices.len().saturating_sub(1));
                        app.selected_unit_pos = 0;
                        app.status_message = format!(
                            "Verified {} slice(s) ({} run(s), {} cache hit(s), {} ms)!",
                            app.slices.len(),
                            rep.oracle_runs,
                            rep.oracle_cache_hits,
                            rep.duration_ms
                        );
                    }
                    Err(e) => {
                        app.status_message = format!("Verification failed: {e}");
                    }
                }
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

    #[test]
    fn tui_renders_and_enforces_dag_bounds_headlessly() {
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

        let mut app = TuiApp::new(&dag, &fds, slices, vec![]);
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
