//! View 1 — all accounts + all currently-running sessions.
//!
//! Top: one block per account with a header line (name · live count ·
//! cost) and four aligned gauges (5h / weekly / extra / fable) showing
//! `[bar] pct  meta`. Bottom: one flat table of every live session
//! across every account, grouped by project (alphabetical) with
//! sessions ordered by pid within each group so rows stay put as
//! sessions toggle active/idle.

use super::widgets::{fmt_tokens_compact, gauge_color, render_footer};
use super::{PerAccount, SessionRef};
use crate::live_session::{Activity, SessionState};
use crate::live_usage::{refresh_interval, LiveUsage};
use chrono::{Local, Utc};
use ratatui::layout::{Constraint, Direction, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Gauge, Paragraph, Row, Table, TableState};
use ratatui::Frame;
use std::collections::HashSet;

/// Lines consumed by one account block: 1 header + 4 gauges + 1 spacer.
const ROWS_PER_ACCOUNT: u16 = 6;

/// How the accounts panel at the top of view 1 is drawn. Cycled with `a`
/// and persisted as `overview_accounts_panel` in `accounts.toml`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AccountsPanel {
    /// Full gauge block per account — still degrades to compact when the
    /// terminal is too short for it.
    #[default]
    Full,
    /// One summary line per account.
    Compact,
    /// No accounts panel; the sessions table gets the height.
    Hidden,
}

impl AccountsPanel {
    /// Full → compact → hidden → full.
    pub fn cycled(self) -> Self {
        match self {
            AccountsPanel::Full => AccountsPanel::Compact,
            AccountsPanel::Compact => AccountsPanel::Hidden,
            AccountsPanel::Hidden => AccountsPanel::Full,
        }
    }

    /// Config spelling, also used in the toast after a cycle.
    pub fn as_str(self) -> &'static str {
        match self {
            AccountsPanel::Full => "full",
            AccountsPanel::Compact => "compact",
            AccountsPanel::Hidden => "hidden",
        }
    }

    /// Parse the `overview_accounts_panel` config value; anything
    /// unrecognised (or absent) falls back to `Full`.
    pub fn from_config(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("compact") => AccountsPanel::Compact,
            Some("hidden") => AccountsPanel::Hidden,
            _ => AccountsPanel::Full,
        }
    }
}

/// Height of the accounts panel and whether it renders compact, for
/// `n_accounts` accounts in a view of `area_height` rows. Height 0 means
/// the panel is hidden. The panel is capped so the sessions table always
/// keeps at least 5 rows; when the full 6-row-per-account blocks don't
/// fit under that cap, `Full` falls back to one compact line per account
/// so every account stays visible.
pub(super) fn accounts_panel_layout(
    mode: AccountsPanel,
    n_accounts: usize,
    area_height: u16,
) -> (u16, bool) {
    if mode == AccountsPanel::Hidden {
        return (0, false);
    }
    let n = n_accounts as u16;
    let full_want = ROWS_PER_ACCOUNT * n + 2; // +2 for borders
    let max_for_accounts = area_height.saturating_sub(8);
    let compact = mode == AccountsPanel::Compact || full_want > max_for_accounts;
    let want = if compact { n + 2 } else { full_want };
    (want.min(max_for_accounts).max(3), compact)
}

/// What the user has folded in view 1's sessions table. Keyed by stable
/// identities — never row indexes — because the list reorders as sessions
/// come and go.
#[derive(Clone, Debug, Default)]
pub struct Collapse {
    /// `SessionRef::project` of every folded project group. Persisted as
    /// `overview_collapsed_projects` in `accounts.toml`.
    pub projects: HashSet<String>,
    /// `(account, session id)` of sessions whose sub-agent rows are
    /// folded. In-memory only: session ids don't outlive the session.
    pub subagents: HashSet<(String, String)>,
}

impl Collapse {
    fn subagents_folded(&self, s: &SessionRef) -> bool {
        self.subagents
            .iter()
            .any(|(a, sid)| *a == s.account_name && *sid == s.session_id)
    }
}

/// `[start, end)` of the project group holding row `i`: the maximal run
/// of adjacent rows sharing `project` — the same rule the table uses to
/// draw group headers.
pub(super) fn group_bounds(sessions: &[&SessionRef], i: usize) -> (usize, usize) {
    let project = &sessions[i].project;
    let mut start = i;
    while start > 0 && sessions[start - 1].project == *project {
        start -= 1;
    }
    let mut end = i + 1;
    while end < sessions.len() && sessions[end].project == *project {
        end += 1;
    }
    (start, end)
}

/// For every row of `sessions`, the index of the row that stands in for
/// it on screen: itself when visible; the group's first row when its
/// project group is folded (that index is drawn as the group's header);
/// the parent session's row when it's a folded sub-agent. The visible
/// rows are exactly those with `owner[i] == i`, and the values never
/// decrease, so they double as the cursor's stopping points.
pub(super) fn display_owner(sessions: &[&SessionRef], collapse: &Collapse) -> Vec<usize> {
    let mut out = Vec::with_capacity(sessions.len());
    let mut start = 0;
    while start < sessions.len() {
        let (_, end) = group_bounds(sessions, start);
        if collapse.projects.contains(&sessions[start].project) {
            out.extend(std::iter::repeat_n(start, end - start));
        } else {
            // Last session row seen in this group — sub-agent rows are
            // glued directly beneath their parent (see regroup_sessions).
            let mut parent: Option<usize> = None;
            for (i, s) in sessions.iter().enumerate().take(end).skip(start) {
                match &s.subagent {
                    None => {
                        parent = Some(i);
                        out.push(i);
                    }
                    Some(tag) => {
                        let folded_parent = parent.filter(|&p| {
                            let ps = sessions[p];
                            ps.account_name == s.account_name
                                && ps.session_id == tag.parent_session_id
                                && collapse.subagents_folded(ps)
                        });
                        out.push(folded_parent.unwrap_or(i));
                    }
                }
            }
        }
        start = end;
    }
    out
}

/// The rows the cursor can land on, in display order (deduplicated
/// [`display_owner`]).
pub(super) fn nav_stops(owner: &[usize]) -> Vec<usize> {
    let mut stops = owner.to_vec();
    stops.dedup();
    stops
}

/// Move the cursor `delta` stops from `current` (snapped onto the stop at
/// or after it if it isn't one), wrapping around the ends when `wrap`,
/// clamping otherwise.
pub(super) fn step(stops: &[usize], current: usize, delta: isize, wrap: bool) -> usize {
    if stops.is_empty() {
        return current;
    }
    let len = stops.len() as isize;
    let pos = match stops.binary_search(&current) {
        Ok(p) => p,
        Err(p) => p.min(stops.len() - 1),
    } as isize;
    let next = if wrap {
        (pos + delta).rem_euclid(len)
    } else {
        (pos + delta).clamp(0, len - 1)
    };
    stops[next as usize]
}

/// True when row `sel` sits in a folded project group, i.e. the cursor is
/// on that group's header rather than on a session.
pub(super) fn on_folded_header(sessions: &[&SessionRef], collapse: &Collapse, sel: usize) -> bool {
    sessions
        .get(sel)
        .is_some_and(|s| collapse.projects.contains(&s.project))
}

/// Index of the session row that owns sub-agent row `i` (the nearest
/// session row above it with the matching id), if it's still listed.
fn parent_of(sessions: &[&SessionRef], i: usize) -> Option<usize> {
    let tag = sessions[i].subagent.as_ref()?;
    (0..i).rev().find(|&p| {
        let ps = sessions[p];
        ps.subagent.is_none()
            && ps.account_name == sessions[i].account_name
            && ps.session_id == tag.parent_session_id
    })
}

/// True when session row `i` has at least one sub-agent row beneath it.
fn has_subagents(sessions: &[&SessionRef], i: usize) -> bool {
    sessions
        .get(i + 1)
        .is_some_and(|n| n.subagent.is_some() && parent_of(sessions, i + 1) == Some(i))
}

/// Fold or unfold the project group of row `sel` (`Space`). Returns the
/// new selection: the group's first row (its header) when folding.
pub(super) fn toggle_group(sessions: &[&SessionRef], collapse: &mut Collapse, sel: usize) -> usize {
    let Some(s) = sessions.get(sel) else {
        return sel;
    };
    if !collapse.projects.remove(&s.project) {
        collapse.projects.insert(s.project.clone());
        return group_bounds(sessions, sel).0;
    }
    sel
}

/// Collapse one level at row `sel` (`←`): the selected session's (or
/// sub-agent's parent's) sub-agent rows if they're showing, else the
/// project group. Returns the new selection.
pub(super) fn fold(sessions: &[&SessionRef], collapse: &mut Collapse, sel: usize) -> usize {
    let Some(s) = sessions.get(sel) else {
        return sel;
    };
    if collapse.projects.contains(&s.project) {
        return sel;
    }
    let parent = if s.subagent.is_some() {
        parent_of(sessions, sel)
    } else if has_subagents(sessions, sel) {
        Some(sel)
    } else {
        None
    };
    if let Some(p) = parent {
        let ps = sessions[p];
        if !collapse.subagents_folded(ps) {
            collapse
                .subagents
                .insert((ps.account_name.clone(), ps.session_id.clone()));
            return p;
        }
    }
    collapse.projects.insert(s.project.clone());
    group_bounds(sessions, sel).0
}

/// Expand one level at row `sel` (`→`): a folded group first, else the
/// selected session's folded sub-agents. Selection stays put.
pub(super) fn unfold(sessions: &[&SessionRef], collapse: &mut Collapse, sel: usize) -> usize {
    let Some(s) = sessions.get(sel) else {
        return sel;
    };
    if !collapse.projects.remove(&s.project) && s.subagent.is_none() {
        collapse
            .subagents
            .retain(|(a, sid)| !(*a == s.account_name && *sid == s.session_id));
    }
    sel
}

/// Fold every listed project group, or — when they're all folded already —
/// unfold everything (`C`). Returns the new selection.
pub(super) fn toggle_all_groups(
    sessions: &[&SessionRef],
    collapse: &mut Collapse,
    sel: usize,
) -> usize {
    let all_folded = sessions
        .iter()
        .all(|s| collapse.projects.contains(&s.project));
    if all_folded {
        // Clear outright so stale entries for long-gone projects don't
        // pile up in the config either.
        collapse.projects.clear();
        sel
    } else {
        for s in sessions {
            collapse.projects.insert(s.project.clone());
        }
        if sel < sessions.len() {
            group_bounds(sessions, sel).0
        } else {
            sel
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render(
    f: &mut Frame,
    area: Rect,
    accounts: &[&PerAccount],
    sessions: &[&SessionRef],
    selected: Option<usize>,
    sessions_rect: &mut Option<Rect>,
    table_state: &mut TableState,
    // True when view 1's currently-selected row is killable —
    // the case where `Del kill` applies (any non-sub-agent session;
    // observed ones are signalled by pid).
    selected_driven: bool,
    panel: AccountsPanel,
    collapse: &Collapse,
) {
    let (acct_height, compact) = accounts_panel_layout(panel, accounts.len(), area.height);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(acct_height), // per-account gauges
            Constraint::Min(5),              // live sessions table
            Constraint::Length(1),           // footer
        ])
        .split(area);

    if acct_height > 0 {
        render_account_stack(f, rows[0], accounts, compact);
    }
    *sessions_rect = Some(rows[1]);
    render_sessions_table(f, rows[1], sessions, selected, table_state, collapse);
    // `Del kill` only when the selected row is killable (not a sub-agent) —
    // `? help` always. On a folded group header Enter expands instead.
    let on_header = selected.is_some_and(|s| on_folded_header(sessions, collapse, s));
    let mut hint = String::from(if on_header {
        "↑/↓ select · Enter expand · n new"
    } else {
        "↑/↓ select · Enter open · n new"
    });
    if selected_driven {
        hint.push_str(" · Del kill");
    }
    hint.push_str(" · ←/→ fold · a accounts · r refresh limits · ? help");
    render_footer(f, rows[2], "1", &hint, true);
}

fn render_account_stack(f: &mut Frame, area: Rect, accounts: &[&PerAccount], compact: bool) {
    let title = format!(
        "Accounts ({} account{})",
        accounts.len(),
        if accounts.len() == 1 { "" } else { "s" }
    );
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(area);
    f.render_widget(block, area);

    if accounts.is_empty() {
        let p = Paragraph::new(Line::from(Span::styled(
            "no accounts (all ignored?)",
            Style::default().fg(Color::DarkGray),
        )));
        f.render_widget(p, inner);
        return;
    }

    if compact {
        let rows: Vec<CompactAccount> = accounts
            .iter()
            .map(|pa| CompactAccount::from_account(pa))
            .collect();
        render_compact_accounts(f, inner, &rows);
        return;
    }

    // Vertically split the inner area into one slice per account.
    let rows_per = ROWS_PER_ACCOUNT;
    let constraints: Vec<Constraint> = accounts
        .iter()
        .map(|_| Constraint::Length(rows_per))
        .collect();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);

    for (i, pa) in accounts.iter().enumerate() {
        if i >= chunks.len() || chunks[i].height == 0 {
            break;
        }
        render_one_account(f, chunks[i], pa);
    }
}

/// Limit slots of the compact accounts row, in display order. A slot is
/// laid out only when at least one account has that limit.
const COMPACT_SLOTS: [&str; 4] = ["5h", "wk", "fb", "ex"];
/// Mini-bar widths tried, widest first, before bars are dropped.
const COMPACT_BAR_WIDTHS: [usize; 3] = [10, 6, 4];
/// Blank cells before each limit slot.
const COMPACT_GAP: usize = 3;

/// One account's compact-row data, pulled out of [`PerAccount`].
struct CompactAccount {
    name: String,
    /// Sessions currently active (not idle).
    active: usize,
    /// Staleness marker and its color; `None` while the limits are fresh.
    marker: Option<(String, Color)>,
    /// Utilization per [`COMPACT_SLOTS`] entry; `None` when the account
    /// doesn't have that limit.
    pcts: [Option<f64>; 4],
}

impl CompactAccount {
    fn from_account(pa: &PerAccount) -> Self {
        let live = pa.live.as_ref();
        let marker = match live {
            None => Some(("no data".to_string(), Color::DarkGray)),
            Some(lu) => match freshness(lu) {
                Freshness::Fresh => None,
                Freshness::Aging => Some((fmt_cache_age(lu.age_seconds()), Color::Yellow)),
                Freshness::Stale => Some((fmt_cache_age(lu.age_seconds()), Color::Red)),
            },
        };
        CompactAccount {
            name: pa.account.name.clone(),
            active: pa
                .live_sessions
                .iter()
                .filter(|s| s.state == SessionState::Active)
                .count(),
            marker,
            pcts: [
                live.and_then(|l| l.five_hour.as_ref())
                    .map(|w| w.utilization),
                live.and_then(|l| l.seven_day.as_ref())
                    .map(|w| w.utilization),
                live.and_then(|l| l.fable_limit()).map(|w| w.percent),
                live.and_then(|l| l.extra_usage.as_ref())
                    .filter(|e| e.is_enabled)
                    .and_then(|e| e.utilization),
            ],
        }
    }
}

/// Column widths shared by every compact row so names, live dots,
/// markers and limit slots line up across accounts.
#[derive(Debug, PartialEq, Eq)]
struct CompactColumns {
    /// Longest account name.
    name: usize,
    /// Digits of the largest active count.
    count: usize,
    /// Longest staleness marker; 0 when every account is fresh.
    marker: usize,
}

impl CompactColumns {
    fn of(rows: &[CompactAccount]) -> Self {
        CompactColumns {
            name: rows
                .iter()
                .map(|r| r.name.chars().count())
                .max()
                .unwrap_or(0),
            count: rows
                .iter()
                .map(|r| r.active.to_string().len())
                .max()
                .unwrap_or(1),
            marker: rows
                .iter()
                .filter_map(|r| r.marker.as_ref())
                .map(|(m, _)| m.chars().count())
                .max()
                .unwrap_or(0),
        }
    }

    /// Cells before the first limit slot: `name ● N  marker`.
    fn prefix_width(&self) -> usize {
        let marker = if self.marker > 0 { 2 + self.marker } else { 0 };
        self.name + 1 + 2 + self.count + marker
    }
}

/// Which limit slots the compact rows show, and how wide their bars are.
#[derive(Debug, PartialEq, Eq)]
struct CompactLayout {
    /// Mini-bar cells per slot; 0 shows `label pct%` only.
    bar: usize,
    /// Per [`COMPACT_SLOTS`] entry: is the slot laid out.
    slots: [bool; 4],
}

/// Cells of one limit slot: `wk ▰▰▰▱▱▱ 41%`, or `wk 41%` without a bar.
fn compact_slot_width(bar: usize) -> usize {
    let bar = if bar == 0 { 0 } else { bar + 1 };
    2 + 1 + bar + 4
}

/// Fit the compact row into `width` cells. `present` marks the slots at
/// least one account has. Bars shrink first (10 → 6 → 4), then go away,
/// then slots are dropped lowest priority first: ex, fb, wk, 5h. Every
/// shown slot is whole, so nothing is ever clipped mid-token.
fn compact_layout(prefix_width: usize, present: [bool; 4], width: usize) -> CompactLayout {
    let fits = |slots: &[bool; 4], bar: usize| {
        let n = slots.iter().filter(|s| **s).count();
        prefix_width + n * (COMPACT_GAP + compact_slot_width(bar)) <= width
    };
    for bar in COMPACT_BAR_WIDTHS.into_iter().chain([0]) {
        if fits(&present, bar) {
            return CompactLayout {
                bar,
                slots: present,
            };
        }
    }
    let mut slots = present;
    for i in [3, 2, 1, 0] {
        slots[i] = false;
        if fits(&slots, 0) {
            break;
        }
    }
    CompactLayout { bar: 0, slots }
}

/// One compact account line: `name ● N  [marker]   5h ▰▰▱▱ 41%   wk …`.
fn compact_line(
    row: &CompactAccount,
    cols: &CompactColumns,
    layout: &CompactLayout,
) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    let mut spans = vec![
        Span::styled(
            format!("{:<w$} ", row.name, w = cols.name),
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ),
        if row.active > 0 {
            Span::styled(
                format!("● {:<w$}", row.active, w = cols.count),
                Style::default().fg(Color::Green),
            )
        } else {
            Span::styled(format!("○ {:w$}", "", w = cols.count), dim)
        },
    ];
    if cols.marker > 0 {
        let (text, color) = row
            .marker
            .clone()
            .unwrap_or_else(|| (String::new(), Color::DarkGray));
        spans.push(Span::styled(
            format!("  {text:<w$}", w = cols.marker),
            Style::default().fg(color),
        ));
    }
    for (i, label) in COMPACT_SLOTS.iter().enumerate() {
        if !layout.slots[i] {
            continue;
        }
        spans.push(Span::raw(" ".repeat(COMPACT_GAP)));
        let Some(p) = row.pcts[i] else {
            spans.push(Span::raw(" ".repeat(compact_slot_width(layout.bar))));
            continue;
        };
        let color = gauge_color(p);
        spans.push(Span::styled(
            format!("{label} "),
            Style::default().fg(Color::Cyan),
        ));
        if layout.bar > 0 {
            let filled = ((p / 100.0).clamp(0.0, 1.0) * layout.bar as f64).round() as usize;
            spans.push(Span::styled("▰".repeat(filled), Style::default().fg(color)));
            spans.push(Span::styled("▱".repeat(layout.bar - filled) + " ", dim));
        }
        spans.push(Span::styled(
            format!("{:>3}%", p.round().clamp(0.0, 999.0) as i64),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    }
    Line::from(spans)
}

/// One calm line per account — used for the compact panel and when the
/// terminal is too short for the full gauge blocks. Columns are computed
/// across all accounts so they line up; see [`compact_layout`].
fn render_compact_accounts(f: &mut Frame, area: Rect, rows: &[CompactAccount]) {
    let cols = CompactColumns::of(rows);
    let mut present = [false; 4];
    for (i, slot) in present.iter_mut().enumerate() {
        *slot = rows.iter().any(|r| r.pcts[i].is_some());
    }
    let layout = compact_layout(cols.prefix_width(), present, area.width as usize);
    let lines: Vec<Line> = rows
        .iter()
        .map(|r| compact_line(r, &cols, &layout))
        .collect();
    f.render_widget(Paragraph::new(lines), area);
}

fn render_one_account(f: &mut Frame, area: Rect, pa: &PerAccount) {
    // Row 0: name · N live · cache age
    // Row 1: 5h gauge
    // Row 2: weekly gauge
    // Row 3: extra gauge
    // Row 4: fable gauge
    // Row 5: blank spacer
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(area);

    render_account_header(f, rows[0], pa);

    let live = pa.live.as_ref();
    let five_h_pct = live
        .and_then(|l| l.five_hour.as_ref())
        .map(|w| w.utilization);
    let seven_d_pct = live
        .and_then(|l| l.seven_day.as_ref())
        .map(|w| w.utilization);
    let extra_pct = live
        .and_then(|l| l.extra_usage.as_ref())
        .filter(|e| e.is_enabled)
        .and_then(|e| e.utilization);
    let fable_pct = live.and_then(|l| l.fable_limit()).map(|w| w.percent);

    let five_h_meta = live
        .and_then(|l| l.five_hour.as_ref())
        .and_then(|w| w.resets_at)
        .map(|t| {
            let local = t.with_timezone(&Local);
            let mins = (t - Utc::now()).num_minutes().max(0);
            format!("reset {} ({:>3}m)", local.format("%H:%M"), mins)
        })
        .unwrap_or_else(|| {
            if live.is_some_and(|l| l.has_no_five_hour_window()) {
                "none on plan".to_string()
            } else {
                String::new()
            }
        });
    let seven_d_meta = live
        .and_then(|l| l.seven_day.as_ref())
        .and_then(|w| w.resets_at)
        .map(|t| format!("reset {}", t.with_timezone(&Local).format("%a %H:%M")))
        .unwrap_or_default();
    let extra_meta = live
        .and_then(|l| l.extra_usage.as_ref())
        .filter(|e| e.is_enabled)
        .map(|e| {
            let used = e.used_credits.unwrap_or(0.0) / 100.0;
            let limit = e.monthly_limit.unwrap_or(0.0) / 100.0;
            let sym = super::widgets::currency_symbol(e.currency.as_deref());
            format!("{sym}{used:.2} / {sym}{limit:.2}")
        })
        .unwrap_or_default();
    let fable_meta = live
        .and_then(|l| l.fable_limit())
        .and_then(|w| w.resets_at)
        .map(|t| format!("reset {}", t.with_timezone(&Local).format("%a %H:%M")))
        .unwrap_or_default();

    // Fix the meta column width across all four rows so the percent
    // column lines up vertically — otherwise per-row meta length makes
    // the gauge column eat different widths and the percentages drift.
    let meta_col_width = [&five_h_meta, &seven_d_meta, &extra_meta, &fable_meta]
        .iter()
        .map(|m| m.chars().count() as u16)
        .max()
        .unwrap_or(0)
        .min(28);

    render_gauge_row(f, rows[1], "5h", five_h_pct, &five_h_meta, meta_col_width);
    render_gauge_row(
        f,
        rows[2],
        "weekly",
        seven_d_pct,
        &seven_d_meta,
        meta_col_width,
    );
    render_gauge_row(f, rows[3], "extra", extra_pct, &extra_meta, meta_col_width);
    render_gauge_row(f, rows[4], "fable", fable_pct, &fable_meta, meta_col_width);
}

fn render_account_header(f: &mut Frame, area: Rect, pa: &PerAccount) {
    let active_count = pa
        .live_sessions
        .iter()
        .filter(|s| s.state == SessionState::Active)
        .count();
    let live_color = if active_count == 0 {
        Color::DarkGray
    } else {
        Color::Green
    };
    let mut spans = vec![
        Span::styled(
            format!("{:8}", format!("[{}]", pa.account.name)),
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{:>3} live", active_count),
            Style::default().fg(live_color),
        ),
    ];
    // Cache-age indicator — makes it obvious when the bars below are
    // out of date because the daemon stopped or the endpoint backed off.
    // Always reserved as a fixed-width slot so headers line up across
    // accounts regardless of whether one is "0s ago" and another is
    // "59s ago"; absent live data renders as blank padding.
    spans.push(Span::raw(" · "));
    spans.push(cache_age_span(pa.live.as_ref()));
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Width of the cache-age column — right-aligned so "0s ago", "59m ago"
/// and "23h ago" all occupy the same space, keeping headers aligned
/// across accounts.
const CACHE_AGE_WIDTH: usize = 7;

fn cache_age_span(live: Option<&LiveUsage>) -> Span<'static> {
    let Some(lu) = live else {
        // Pad so absent values don't collapse the column.
        return Span::raw(" ".repeat(CACHE_AGE_WIDTH));
    };
    let color = match freshness(lu) {
        Freshness::Stale => Color::Red,
        Freshness::Aging => Color::Yellow,
        Freshness::Fresh => Color::DarkGray,
    };
    let raw = fmt_cache_age(lu.age_seconds());
    Span::styled(
        format!("{raw:>CACHE_AGE_WIDTH$}"),
        Style::default().fg(color),
    )
}

/// How current an account's cached limits are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Freshness {
    /// Within two refresh intervals — the routine case.
    Fresh,
    /// Older than two refresh intervals but not yet [`LiveUsage::is_stale`].
    Aging,
    /// [`LiveUsage::is_stale`]: a fetch has likely failed.
    Stale,
}

fn freshness(lu: &LiveUsage) -> Freshness {
    let refresh = refresh_interval().as_secs() as i64;
    if lu.is_stale() {
        Freshness::Stale
    } else if lu.age_seconds() > 2 * refresh {
        Freshness::Aging
    } else {
        Freshness::Fresh
    }
}

/// `42s ago` / `3m ago` / `5h ago`.
fn fmt_cache_age(age: i64) -> String {
    if age < 60 {
        format!("{age}s ago")
    } else if age < 3600 {
        format!("{}m ago", age / 60)
    } else {
        format!("{}h ago", age / 3600)
    }
}

/// Lay out a single gauge row as:
///   `  LABEL  [============bar============]  PCT   meta…`
/// with fixed-width label / pct / meta columns so multiple rows line up.
/// `meta_col_chars` is the max meta width across rows in this account block.
fn render_gauge_row(
    f: &mut Frame,
    area: Rect,
    label: &str,
    pct_opt: Option<f64>,
    meta: &str,
    meta_col_chars: u16,
) {
    const LABEL_WIDTH: u16 = 10; // "  weekly  " — fits longest label "weekly"
    const PCT_WIDTH: u16 = 8; //  "  100.0% "
    let meta_width = if meta_col_chars == 0 {
        1
    } else {
        meta_col_chars + 2
    };

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(LABEL_WIDTH),
            Constraint::Min(8),
            Constraint::Length(PCT_WIDTH),
            Constraint::Length(meta_width),
        ])
        .split(area);

    let label_p = Paragraph::new(Line::from(Span::styled(
        format!("  {label}"),
        Style::default().fg(Color::Cyan),
    )));
    f.render_widget(label_p, cols[0]);

    match pct_opt {
        Some(p) => {
            let ratio = (p / 100.0).clamp(0.0, 1.0);
            let color = gauge_color(p);
            let gauge = Gauge::default()
                .gauge_style(Style::default().fg(color))
                .ratio(ratio)
                .label(""); // we render our own percentage column next to it
            f.render_widget(gauge, cols[1]);
            let pct_p = Paragraph::new(Line::from(Span::styled(
                format!("{p:>5.1}% "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            )));
            f.render_widget(pct_p, cols[2]);
        }
        None => {
            let dim = Paragraph::new(Line::from(Span::styled(
                "—".repeat(cols[1].width as usize),
                Style::default().fg(Color::DarkGray),
            )));
            f.render_widget(dim, cols[1]);
            let pct_p = Paragraph::new(Line::from(Span::styled(
                "  n/a ",
                Style::default().fg(Color::DarkGray),
            )));
            f.render_widget(pct_p, cols[2]);
        }
    }

    if !meta.is_empty() {
        let meta_p = Paragraph::new(Line::from(Span::styled(
            format!(" {meta}"),
            Style::default().fg(Color::DarkGray),
        )));
        f.render_widget(meta_p, cols[3]);
    }
}

fn render_sessions_table(
    f: &mut Frame,
    area: Rect,
    sessions: &[&SessionRef],
    selected: Option<usize>,
    table_state: &mut TableState,
    collapse: &Collapse,
) {
    // Sub-agent rows are excluded from the session tallies — the title
    // and group headers keep counting sessions, exactly as before they
    // became selectable rows.
    let parent_count = sessions.iter().filter(|s| s.subagent.is_none()).count();
    let active_count = sessions
        .iter()
        .filter(|s| s.subagent.is_none() && s.state == SessionState::Active)
        .count();
    let idle_count = parent_count - active_count;
    let title = if idle_count == 0 {
        format!("Sessions — {active_count} active")
    } else {
        format!("Sessions — {active_count} active · {idle_count} idle")
    };
    let mut block = Block::default().borders(Borders::ALL).title(title);

    if sessions.is_empty() {
        *table_state = TableState::default();
        let inner = block.inner(area);
        f.render_widget(block, area);
        let p = Paragraph::new(Line::from(Span::styled(
            "no sessions touched in the last 2h — start a session or press `r` to rescan",
            Style::default().fg(Color::DarkGray),
        )));
        f.render_widget(p, inner);
        return;
    }

    // Responsive columns — added in priority order as the screen widens.
    // Base columns need ~61 chars (6 columns + 5 spacers + 2 borders, with
    // the model column at 21); each extra column adds (length + 1 spacer).
    // Thresholds include a small buffer so columns don't appear right at
    // the edge of fitting and crop the rightmost `state` column. On
    // narrower screens, limit share outranks token-flow detail, so
    // `show_limits` now gates in at width ≥ 98, ahead of `show_io`
    // (≥ 112) and `show_cache` (≥ 121). The 5h%/wk% rate-limit columns
    // still render positionally right after `price` (when it's shown),
    // regardless of when they gate in.
    let w = area.width;
    let show_ctx = w >= 72;
    let show_status = w >= 84;
    let show_limits = w >= 98;
    let show_io = w >= 112;
    let show_cache = w >= 121;
    // Price is data-gated rather than width-gated: while the account is
    // inside plan limits every session prices at 0, so a column of
    // "€0.00" is pure noise — show it only once at least one row (session
    // or sub-agent) carries a real price. Threshold matches the cell
    // renderer's own zero test.
    let show_price = sessions.iter().any(|s| s.price > 0.005);

    // `sessions` is already grouped by project (alphabetical), with
    // pid ascending within each group — sort lives in flatten_sessions
    // so selection indexes match visible row order.
    let ordered: &[&SessionRef] = sessions;
    // Which rows are folded away (owner != self) — see display_owner.
    let owner = display_owner(ordered, collapse);

    let now = Utc::now();
    // Compute column count up front so header rows pad correctly.
    // Base: account, age, tokens, model, state = 5.
    let mut col_count = 5;
    if show_status {
        col_count += 1;
    }
    if show_ctx {
        col_count += 1;
    }
    if show_io {
        col_count += 1;
    }
    if show_cache {
        col_count += 1;
    }
    if show_price {
        col_count += 1;
    }
    if show_limits {
        col_count += 2;
    }

    // Pad project names to the widest one so the "x/y active" count
    // lines up vertically across all group headers regardless of name
    // length or digit count.
    let max_project_len = ordered
        .iter()
        .map(|s| {
            if s.project.is_empty() {
                "(unknown)".len()
            } else {
                s.project.chars().count()
            }
        })
        .max()
        .unwrap_or(0);

    let mut rows: Vec<Row> = Vec::with_capacity(ordered.len() + 8);
    // Visual row index of the selected session, plus the row scrolling
    // up should stop at — the group's blank+header rows when the cursor
    // sits on the first session of a group, so the "▾ project" line
    // scrolls into view together with the selection.
    let mut selected_row: Option<usize> = None;
    let mut selected_anchor: Option<usize> = None;
    // Visual row index of every session row (blank/header rows excluded)
    // so the off-screen counter counts agents, not table rows.
    let mut session_rows: Vec<usize> = Vec::with_capacity(ordered.len());
    // Project-header rows carry no column data, so they're repainted as
    // one full-width line after the table renders (see overlay below).
    // ratatui would otherwise clip the "▾ project  x/y active" text to the
    // account column. Collect (row index, line) for each header here.
    let mut project_headers: Vec<(usize, Line)> = Vec::new();
    let mut group_start = 0usize;
    while group_start < ordered.len() {
        let project = &ordered[group_start].project;
        let mut group_end = group_start + 1;
        while group_end < ordered.len() && ordered[group_end].project == *project {
            group_end += 1;
        }
        let group = &ordered[group_start..group_end];
        let active_in_group = group
            .iter()
            .filter(|s| s.subagent.is_none() && s.state == SessionState::Active)
            .count();
        let total_in_group = group.iter().filter(|s| s.subagent.is_none()).count();
        let label = if project.is_empty() {
            "(unknown)"
        } else {
            project.as_str()
        };
        let label_pad = max_project_len.saturating_sub(label.chars().count());
        let count_text = format!("{active_in_group}/{total_in_group} active");
        let any_active = active_in_group > 0;
        let project_color = if any_active {
            Color::Cyan
        } else {
            Color::DarkGray
        };

        // Blank spacer row before every group — separates groups from
        // each other and gives the first group breathing room under
        // the column-header row.
        let mut blank: Vec<Cell> = Vec::with_capacity(col_count);
        for _ in 0..col_count {
            blank.push(Cell::from(""));
        }
        rows.push(Row::new(blank));

        // A folded group shows only this header (▸ instead of ▾). It is
        // a cursor stop of its own — selection index = the group's first
        // row — so it renders in the selection colour when selected.
        let folded = collapse.projects.contains(project);
        let header_selected = folded && selected == Some(group_start);
        let marker = if folded { "▸" } else { "▾" };
        let label_style = if header_selected {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(project_color)
                .add_modifier(Modifier::BOLD)
        };
        let mut header_spans = vec![
            Span::styled(format!("{marker} {label}"), label_style),
            Span::raw(" ".repeat(label_pad + 2)),
            Span::styled(count_text, Style::default().fg(Color::DarkGray)),
        ];
        if folded {
            let agents = group.iter().filter(|s| s.subagent.is_some()).count();
            if agents > 0 {
                header_spans.push(Span::styled(
                    format!(" · {agents} agent{}", if agents == 1 { "" } else { "s" }),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            header_spans.push(Span::styled(
                " · folded",
                Style::default().fg(Color::DarkGray),
            ));
        }
        let header_line = Line::from(header_spans);
        if header_selected {
            selected_row = Some(rows.len());
            // Pull the blank spacer above into view along with it.
            selected_anchor = Some(rows.len().saturating_sub(1));
        }
        project_headers.push((rows.len(), header_line.clone()));
        let mut header_cells: Vec<Cell> = Vec::with_capacity(col_count);
        header_cells.push(Cell::from(header_line));
        for _ in 1..col_count {
            header_cells.push(Cell::from(""));
        }
        rows.push(Row::new(header_cells));

        if folded {
            group_start = group_end;
            continue;
        }

        for (offset, s) in group.iter().enumerate() {
            let idx = group_start + offset;
            // Sub-agent row folded under its parent session.
            if owner[idx] != idx {
                continue;
            }
            // Sub-agent rows folded beneath this session: they follow it
            // directly, so count the run that points back at it.
            let folded_agents = owner[idx + 1..group_end]
                .iter()
                .take_while(|&&o| o == idx)
                .count();
            let age_secs = (now - s.state_since).num_seconds().max(0);
            let is_selected = selected == Some(group_start + offset);
            if is_selected {
                selected_row = Some(rows.len());
                selected_anchor = Some(if offset == 0 {
                    rows.len().saturating_sub(2)
                } else {
                    rows.len()
                });
            }
            let arrow = if is_selected { "▶ " } else { "  " };
            // Sub-agent child row — same indented ↳ look as before, but
            // now a first-class selectable row: ↑/↓ steps onto it and
            // Enter opens its transcript in the session-detail view.
            if s.subagent.is_some() {
                session_rows.push(rows.len());
                rows.push(subagent_row(
                    s,
                    now,
                    is_selected,
                    show_status,
                    show_ctx,
                    show_io,
                    show_cache,
                    show_price,
                    show_limits,
                ));
                continue;
            }
            // A session mewxi just asked to close: every column dashes
            // out and the status reads a red `killing` so it's instantly
            // clear the agent is going away. Built before the normal row
            // so the dead session's stale token/model/state values never
            // flash.
            if s.killing {
                let dash = || Cell::from(Span::styled("—", Style::default().fg(Color::DarkGray)));
                let mut cells: Vec<Cell> = vec![Cell::from(format!("  {arrow}—")), dash()];
                if show_status {
                    cells.push(Cell::from(Span::styled(
                        "killing",
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                    )));
                }
                if show_ctx {
                    cells.push(dash());
                }
                cells.push(dash()); // tokens
                if show_io {
                    cells.push(dash());
                }
                if show_cache {
                    cells.push(dash());
                }
                if show_price {
                    cells.push(dash());
                } // price
                if show_limits {
                    cells.push(dash()); // 5h%
                    cells.push(dash()); // wk%
                }
                cells.push(dash()); // model
                cells.push(dash()); // state
                let style = if is_selected {
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                session_rows.push(rows.len());
                rows.push(Row::new(cells).style(style));
                continue;
            }
            let state_label = match s.state {
                SessionState::Active => "active",
                SessionState::Idle => "idle",
            };
            let state_color = match s.state {
                SessionState::Active => Color::Green,
                SessionState::Idle => Color::DarkGray,
            };
            let base_style = if is_selected {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else if s.state == SessionState::Idle {
                Style::default().fg(Color::DarkGray)
            } else {
                Style::default()
            };
            let account_cell = if folded_agents > 0 {
                Cell::from(Line::from(vec![
                    Span::raw(format!("  {arrow}{}", s.account_name)),
                    Span::styled(
                        format!(
                            " ▸ {folded_agents} agent{}",
                            if folded_agents == 1 { "" } else { "s" }
                        ),
                        Style::default().fg(Color::Cyan),
                    ),
                ]))
            } else {
                Cell::from(format!("  {arrow}{}", s.account_name))
            };
            let mut cells: Vec<Cell> = vec![account_cell, Cell::from(fmt_age(age_secs))];
            if show_status {
                let (lbl, color) = activity_display(&s.activity);
                cells.push(Cell::from(Span::styled(lbl, Style::default().fg(color))));
            }
            if show_ctx {
                cells.push(Cell::from(fmt_ctx(
                    s.current_context,
                    s.context_cap,
                    s.context_estimated,
                )));
            }
            cells.push(Cell::from(fmt_tokens_compact(s.tokens)));
            if show_io {
                cells.push(Cell::from(format!(
                    "{}/{}",
                    fmt_tokens_compact(s.totals.input),
                    fmt_tokens_compact(s.totals.output),
                )));
            }
            if show_cache {
                cells.push(Cell::from(fmt_tokens_compact(s.totals.cache_read)));
            }
            if show_price {
                let sym = super::widgets::currency_symbol(s.price_currency.as_deref());
                if s.price > 0.005 {
                    let text = format!("~{sym}{:.2}", s.price);
                    cells.push(if is_selected {
                        Cell::from(text)
                    } else {
                        Cell::from(Span::styled(text, Style::default().fg(Color::Green)))
                    });
                } else {
                    let text = format!("{sym}0.00");
                    cells.push(if is_selected {
                        Cell::from(text)
                    } else {
                        Cell::from(Span::styled(text, Style::default().fg(Color::DarkGray)))
                    });
                }
            }
            if show_limits {
                let limit_cell = |v: Option<f64>| -> Cell<'static> {
                    match v {
                        None => Cell::from(Span::styled("—", Style::default().fg(Color::DarkGray))),
                        Some(v) => {
                            let text = if v >= 9.95 {
                                format!("{v:.0}%")
                            } else {
                                format!("{v:.1}%")
                            };
                            if v < 0.05 {
                                Cell::from(Span::styled(text, Style::default().fg(Color::DarkGray)))
                            } else {
                                Cell::from(text)
                            }
                        }
                    }
                };
                cells.push(limit_cell(s.limit_5h_pct));
                cells.push(limit_cell(s.limit_wk_pct));
            }
            // Model + thinking budget, e.g. `opus:xhigh` / `sonnet-4-6[1M]:medium`.
            // The effort suffix is omitted when the model has no effort
            // support (Haiku) or nothing is configured, and coloured on the
            // same thermometer gradient as the session-detail badge.
            let model_label = super::view_session::trim_model(&s.model).into_owned();
            let model_cell = match s.effort.as_deref() {
                Some(eff) => Cell::from(Line::from(vec![
                    Span::raw(model_label),
                    Span::styled(
                        format!(":{eff}"),
                        Style::default().fg(super::view_session::effort_color(eff)),
                    ),
                ])),
                None => Cell::from(model_label),
            };
            cells.push(model_cell);
            cells.push(Cell::from(Span::styled(
                state_label,
                Style::default().fg(state_color),
            )));
            session_rows.push(rows.len());
            rows.push(Row::new(cells).style(base_style));
        }

        group_start = group_end;
    }

    // Account names are indented by 4 chars under project headers ("  ▶ "
    // or "    "), so the column label needs the same lead-in to line up.
    let mut header_labels: Vec<&'static str> = vec!["    account", "age"];
    let mut constraints: Vec<Constraint> = vec![Constraint::Min(14), Constraint::Length(6)];
    if show_status {
        header_labels.push("status");
        // Longest label is "delegating" (10 chars); pad to 11 so the
        // header "status" + value never bump the next column.
        constraints.push(Constraint::Length(11));
    }
    if show_ctx {
        header_labels.push("ctx");
        constraints.push(Constraint::Length(5));
    }
    header_labels.push("tokens");
    constraints.push(Constraint::Length(8));
    if show_io {
        header_labels.push("in/out");
        // "999k/999k" = 9 chars, "1.00M/1.00M" worst case = 11. Header
        // "in/out" is 6 chars. Give it 11 so both values stay legible.
        constraints.push(Constraint::Length(11));
    }
    if show_cache {
        header_labels.push("cache");
        constraints.push(Constraint::Length(7));
    }
    if show_price {
        header_labels.push("price");
        constraints.push(Constraint::Length(9));
    }
    if show_limits {
        header_labels.push("5h%");
        constraints.push(Constraint::Length(6));
        header_labels.push("wk%");
        constraints.push(Constraint::Length(6));
    }
    header_labels.push("model");
    // Worst case is `sonnet-4-6[1M]:medium` (21 chars); size to fit so the
    // thinking-budget suffix never gets clipped.
    constraints.push(Constraint::Length(21));
    header_labels.push("state");
    constraints.push(Constraint::Length(7));

    let row_count = rows.len();

    // Stateful render so a selection past the visible window scrolls the
    // table. The offset persists across frames (owned by the run loop);
    // ratatui only ever scrolls the minimum needed to keep the selected
    // row visible, so the list stays put while the cursor moves within
    // the window and follows it once it hits an edge. The anchor pulls
    // the offset back up to the group header when scrolling upward.
    table_state.select(selected_row);
    if let Some(anchor) = selected_anchor {
        if table_state.offset() > anchor {
            *table_state.offset_mut() = anchor;
        }
    }
    if table_state.offset() >= row_count {
        *table_state.offset_mut() = row_count.saturating_sub(1);
    }

    // Off-screen agent counter on the bottom border. ratatui adjusts the
    // offset during render to keep the selection visible, but the border
    // title must be baked in beforehand — so replicate that adjustment
    // (all rows are height 1) to know which window will actually be drawn.
    let viewport = area.height.saturating_sub(3) as usize; // 2 borders + header row
    let mut final_offset = table_state.offset();
    if let Some(sel) = selected_row {
        if sel < final_offset {
            final_offset = sel;
        } else if viewport > 0 && sel >= final_offset + viewport {
            final_offset = sel + 1 - viewport;
        }
    }
    let above = session_rows.iter().filter(|&&r| r < final_offset).count();
    let below = session_rows
        .iter()
        .filter(|&&r| r >= final_offset + viewport)
        .count();
    let mut parts: Vec<String> = Vec::new();
    if above > 0 {
        parts.push(format!("↑ {above}"));
    }
    if below > 0 {
        parts.push(format!("↓ {below}"));
    }
    if !parts.is_empty() {
        // Successive left-aligned titles render one space apart, so this
        // lands right after "Sessions — N active · N idle" on the top
        // border.
        block = block.title(Line::from(Span::styled(
            format!("· {} off-screen", parts.join(" · ")),
            Style::default().fg(Color::DarkGray),
        )));
    }

    let table = Table::new(rows, constraints)
        .header(
            Row::new(header_labels).style(
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            ),
        )
        // ratatui 0.28 defaults Table to Flex::Start, so Constraint::Min
        // no longer absorbs leftover width — the project column would sit
        // at 14 chars and leave a gap after the rightmost column. Legacy
        // flex restores the "fill remaining space" behavior.
        .flex(Flex::Legacy)
        .block(block);

    f.render_stateful_widget(table, area, table_state);

    // Repaint each visible project header as one full-width line. The table
    // clipped it to the account column (header rows have no column data), so
    // draw the full "▾ project  x/y active" line over the top, spanning the
    // inner width. `final_offset`/`viewport` mirror the window the table
    // actually drew — the same values the off-screen counter relies on — so
    // the y positions line up. Header text is a prefix of the full line, so
    // overwriting from the same x fully covers the clipped remnant.
    let inner_x = area.x + 1;
    let inner_y = area.y + 1;
    let inner_w = area.width.saturating_sub(2);
    let buf = f.buffer_mut();
    for (hr, line) in &project_headers {
        if *hr < final_offset || *hr >= final_offset + viewport {
            continue;
        }
        let y = inner_y + 1 + (*hr - final_offset) as u16;
        buf.set_line(inner_x, y, line, inner_w);
    }
}

/// One indented child row beneath a session for a sub-agent it is
/// currently running (`s.subagent` is `Some`) — either a plain Agent/Task
/// delegation, or one of a Workflow's internal `agent()` calls (tagged
/// with a `⚙ <workflow name>` prefix so the two aren't confused). An agent
/// can itself spawn further agents, so rows carry a `depth` (1 for agents
/// launched by the session's own transcript, 2+ for agents launched by
/// another agent) and indent two extra columns per level beyond 1 — the
/// scanner already hands rows to us in DFS order, so a nested agent's row
/// simply follows its parent's with a deeper indent, no separate tree walk
/// needed here. These rows only exist while the delegation is live (dropped
/// the moment its completion is detected), so the row is styled to read as
/// *active* — readable text, a coloured live-activity column, and a green
/// `active` state — rather than reusing the dim style idle sessions wear.
/// When selected, the row wears the same arrow + yellow-bold chrome as a
/// session row. Cost, tokens and context all come from the sub-agent's
/// own transcript, which never overlaps the parent session row's figures.
/// The caption is live: Claude Code's own agent panel label (the
/// `subagentStatusLine` feed) is shown when fresh, else once the agent has
/// narrated ("Now checking the rendering code…") that narration replaces
/// the launch description, which goes stale the moment work begins. When
/// the transcript tail additionally shows the agent mid-tool-call, a live
/// action (e.g. `Read(view_all.rs)`) is appended — the caption is truncated
/// in that case to keep the action visible on typical widths; with no
/// action it renders in full.
#[allow(clippy::too_many_arguments)]
fn subagent_row(
    s: &SessionRef,
    now: chrono::DateTime<chrono::Utc>,
    is_selected: bool,
    show_status: bool,
    show_ctx: bool,
    show_io: bool,
    show_cache: bool,
    show_price: bool,
    show_limits: bool,
) -> Row<'static> {
    let (dim, text) = if is_selected {
        let sel = Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD);
        (sel, sel)
    } else {
        (
            Style::default().fg(Color::DarkGray),
            Style::default().fg(Color::Gray),
        )
    };
    // Indent two further than the session's "  ▶ name" so the tree nests,
    // then two more per level of nesting beyond depth 1 so an agent spawned
    // by another agent reads as a child of that row rather than a sibling:
    //   ▾ project
    //     ▶ account                 (session)
    //       ↳ general-purpose · …   (sub-agent, depth 1)
    //         ↳ Explore · …         (nested sub-agent, depth 2 — spawned by the row above)
    // The selection arrow slots into the indent so the ↳ stays put at every depth.
    let depth = s.subagent.as_ref().map(|t| t.depth).unwrap_or(1).max(1);
    let indent = "  ".repeat((depth - 1) as usize);
    let lead = if is_selected {
        format!("{indent}    ▶ ↳ ")
    } else {
        format!("{indent}      ↳ ")
    };
    let lead_style = if is_selected {
        text
    } else {
        Style::default().fg(Color::Cyan)
    };
    let mut label = vec![Span::styled(lead, lead_style)];
    let tag = s.subagent.as_ref();
    if let Some(name) = tag.and_then(|t| t.workflow.as_ref()) {
        label.push(Span::styled(
            format!("⚙ {name} › "),
            Style::default().fg(Color::Yellow),
        ));
    }
    let agent_type = tag.and_then(|t| t.agent_type.clone());
    let action = tag.and_then(|t| t.current_action.clone());
    // Precedence is fidelity order: Claude Code's own panel label (fed by
    // `subagentStatusLine`) beats the agent's own narration, which beats
    // the static launch description — each is a fallback for the one
    // before it going stale or never having arrived.
    let description = tag
        .and_then(|t| t.status_label.clone())
        .or_else(|| tag.and_then(|t| t.narration.clone()))
        .or_else(|| tag.map(|t| t.description.clone()))
        .unwrap_or_default();
    // A live action competes with the caption for row width, so shrink
    // the caption to make room; with no action it's shown in full.
    let description = if action.is_some() {
        let mut truncated: String = description.chars().take(32).collect();
        if description.chars().count() > 32 {
            truncated.push('…');
        }
        truncated
    } else {
        description
    };
    match agent_type {
        Some(t) => {
            label.push(Span::styled(
                t,
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::BOLD),
            ));
            label.push(Span::styled(format!(" · {description}"), text));
        }
        None => label.push(Span::styled(description, text)),
    }
    // Appended after the match so it lands in both branches: the live
    // caption of whatever tool call the agent is currently on, styled
    // cyan (matching the `↳` lead) to read as the "live" part of the row,
    // or the uniform selection color when the row is selected.
    if let Some(action) = action {
        let action_style = if is_selected {
            text
        } else {
            Style::default().fg(Color::Cyan)
        };
        label.push(Span::styled(format!(" — {action}"), action_style));
    }
    let age = (now - s.last_activity).num_seconds().max(0);
    let mut cells: Vec<Cell> = vec![
        Cell::from(Line::from(label)),
        Cell::from(Span::styled(fmt_age(age), dim)),
    ];
    if show_status {
        let (lbl, color) = activity_display(&s.activity);
        cells.push(Cell::from(Span::styled(lbl, Style::default().fg(color))));
    }
    if show_ctx {
        cells.push(Cell::from(Span::styled(
            fmt_ctx(s.current_context, s.context_cap, s.context_estimated),
            text,
        )));
    }
    cells.push(Cell::from(Span::styled(fmt_tokens_compact(s.tokens), text)));
    // in/out and cache mirror a session row so the cache-heavy split is
    // visible (a sub-agent's tokens are mostly cache reads). The figures
    // come from the sub-agent's own transcript and don't overlap the
    // parent session's totals.
    if show_io {
        cells.push(Cell::from(Span::styled(
            format!(
                "{}/{}",
                fmt_tokens_compact(s.totals.input),
                fmt_tokens_compact(s.totals.output),
            ),
            text,
        )));
    }
    if show_cache {
        cells.push(Cell::from(Span::styled(
            fmt_tokens_compact(s.totals.cache_read),
            text,
        )));
    }
    // Price of the sub-agent's own transcript ($0.00 while the account
    // is within plan limits). Doesn't overlap the parent session row's
    // figure (zero sidechain records land in the parent), so showing
    // both never double-counts within the table.
    if show_price {
        let sym = super::widgets::currency_symbol(s.price_currency.as_deref());
        if s.price > 0.005 {
            cells.push(Cell::from(Span::styled(
                format!("~{sym}{:.2}", s.price),
                text,
            )));
        } else {
            cells.push(Cell::from(Span::styled(format!("{sym}0.00"), dim)));
        }
    }
    if show_limits {
        cells.push(Cell::from(Span::styled("—", dim)));
        cells.push(Cell::from(Span::styled("—", dim)));
    }
    // Model + thinking budget (`haiku-4.5` / `sonnet-4.6:high`), same shape
    // as a session row. The effort is the parent's level the agent inherits;
    // absent when the agent's model has no effort support.
    let model_label = super::view_session::trim_model(&s.model).into_owned();
    let model_cell = match s.effort.as_deref() {
        Some(eff) => Cell::from(Line::from(vec![
            Span::styled(model_label, text),
            Span::styled(
                format!(":{eff}"),
                Style::default().fg(super::view_session::effort_color(eff)),
            ),
        ])),
        None => Cell::from(Span::styled(model_label, text)),
    };
    cells.push(model_cell);
    cells.push(Cell::from(Span::styled(
        "active",
        Style::default().fg(Color::Green),
    )));
    Row::new(cells)
}

fn activity_display(a: &Activity) -> (String, Color) {
    let color = match a {
        Activity::Waiting => Color::DarkGray,
        Activity::Starting => Color::Cyan,
        Activity::Thinking => Color::Cyan,
        Activity::Writing => Color::Green,
        Activity::Reading => Color::Blue,
        Activity::Editing => Color::Yellow,
        Activity::Searching => Color::Blue,
        Activity::Fetching => Color::Blue,
        Activity::Running => Color::Magenta,
        Activity::Delegating => Color::Magenta,
        Activity::Asking => Color::Yellow,
        Activity::Awaiting => Color::Red,
        Activity::Compacting => Color::LightBlue,
        Activity::Tool(_) => Color::White,
    };
    (a.label(), color)
}

fn fmt_ctx(current: Option<u64>, cap: Option<u64>, estimated: bool) -> String {
    match (current, cap) {
        (Some(c), Some(cap)) if cap > 0 => {
            let pct = (c as f64 / cap as f64 * 100.0).round() as u32;
            let mark = if estimated { "~" } else { "" };
            format!("{mark}{pct}%")
        }
        _ => "—".into(),
    }
}

/// Age column is 6 chars wide. Always include the next-finer unit so the
/// value ticks visibly every second/minute rather than freezing between
/// rollovers — when the marker flips the column has to *look* like it
/// reset, which is invisible if "5m" sits there for 60s before becoming
/// "6m". Max widths: "59m59s", "23h59m", "99d23h" — all exactly 6 chars.
fn fmt_age(secs: i64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else if secs < 86400 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d{}h", secs / 86400, (secs % 86400) / 3600)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        accounts_panel_layout, display_owner, fold, group_bounds, nav_stops, on_folded_header,
        step, toggle_all_groups, toggle_group, unfold, AccountsPanel, Collapse,
    };
    use crate::tui::{SessionRef, SubAgentTag};

    /// Minimal row — only the grouping / parent keys carry meaning.
    fn row(project: &str, sid: &str, parent: Option<&str>) -> SessionRef {
        SessionRef {
            account_name: "acct".into(),
            session_id: sid.into(),
            pid: 1,
            project: project.into(),
            cwd: std::path::PathBuf::new(),
            transcript_path: std::path::PathBuf::new(),
            last_activity: chrono::Utc::now(),
            state_since: chrono::Utc::now(),
            model: String::new(),
            active_model: String::new(),
            tokens: 0,
            totals: crate::stats::UsageTotals::default(),
            current_context: None,
            context_cap: None,
            context_estimated: false,
            state: crate::live_session::SessionState::Active,
            activity: crate::live_session::Activity::Waiting,
            permission_mode: None,
            effort: None,
            killing: false,
            subagent: parent.map(|p| SubAgentTag {
                parent_session_id: p.into(),
                agent_type: None,
                description: String::new(),
                workflow: None,
                current_action: None,
                narration: None,
                status_label: None,
                depth: 1,
            }),
            limit_5h_pct: None,
            limit_wk_pct: None,
            price: 0.0,
            price_currency: None,
        }
    }

    /// alpha: s1 (+a1, a2), s2 · beta: s3 (+a3) · gamma: s4
    fn fixture() -> Vec<SessionRef> {
        vec![
            row("alpha", "s1", None),       // 0
            row("alpha", "a1", Some("s1")), // 1
            row("alpha", "a2", Some("s1")), // 2
            row("alpha", "s2", None),       // 3
            row("beta", "s3", None),        // 4
            row("beta", "a3", Some("s3")),  // 5
            row("gamma", "s4", None),       // 6
        ]
    }

    fn refs(v: &[SessionRef]) -> Vec<&SessionRef> {
        v.iter().collect()
    }

    fn folded_projects(names: &[&str]) -> Collapse {
        Collapse {
            projects: names.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn panel_cycles_full_compact_hidden() {
        let p = AccountsPanel::Full;
        assert_eq!(p.cycled(), AccountsPanel::Compact);
        assert_eq!(p.cycled().cycled(), AccountsPanel::Hidden);
        assert_eq!(p.cycled().cycled().cycled(), AccountsPanel::Full);
    }

    #[test]
    fn panel_config_round_trips_and_defaults_to_full() {
        for p in [
            AccountsPanel::Full,
            AccountsPanel::Compact,
            AccountsPanel::Hidden,
        ] {
            assert_eq!(AccountsPanel::from_config(Some(p.as_str())), p);
        }
        assert_eq!(
            AccountsPanel::from_config(Some(" Hidden ")),
            AccountsPanel::Hidden
        );
        assert_eq!(
            AccountsPanel::from_config(Some("bogus")),
            AccountsPanel::Full
        );
        assert_eq!(AccountsPanel::from_config(None), AccountsPanel::Full);
    }

    #[test]
    fn panel_layout_full_fits_on_tall_terminal() {
        // 2 accounts × 6 + 2 borders = 14 ≤ 60 - 8.
        assert_eq!(
            accounts_panel_layout(AccountsPanel::Full, 2, 60),
            (14, false)
        );
    }

    #[test]
    fn panel_layout_full_degrades_to_compact_when_short() {
        // 14 > 20 - 8 = 12 → compact: 2 lines + 2 borders.
        assert_eq!(accounts_panel_layout(AccountsPanel::Full, 2, 20), (4, true));
    }

    #[test]
    fn panel_layout_compact_and_hidden_are_honoured() {
        assert_eq!(
            accounts_panel_layout(AccountsPanel::Compact, 2, 60),
            (4, true)
        );
        assert_eq!(
            accounts_panel_layout(AccountsPanel::Hidden, 2, 60),
            (0, false)
        );
    }

    mod compact {
        use super::super::{
            compact_layout, render_account_stack, render_compact_accounts, CompactAccount,
            CompactColumns, CompactLayout,
        };
        use crate::live_usage::WindowUsage;
        use crate::live_usage::{ExtraUsage, LimitEntry, LimitModel, LimitScope, LiveUsage};
        use crate::tui::PerAccount;
        use ratatui::backend::TestBackend;
        use ratatui::layout::Rect;
        use ratatui::style::Color;
        use ratatui::Terminal;

        fn window(pct: f64) -> Option<WindowUsage> {
            Some(WindowUsage {
                utilization: pct,
                resets_at: None,
            })
        }

        fn fable(pct: f64) -> LimitEntry {
            LimitEntry {
                kind: "weekly_scoped".into(),
                percent: pct,
                resets_at: None,
                is_active: true,
                scope: Some(LimitScope {
                    model: Some(LimitModel {
                        display_name: Some("Fable".into()),
                    }),
                }),
            }
        }

        fn live(age_secs: i64) -> LiveUsage {
            LiveUsage {
                five_hour: None,
                seven_day: None,
                extra_usage: None,
                limits: Vec::new(),
                fetched_at: chrono::Utc::now() - chrono::Duration::seconds(age_secs),
                cache_schema_version: 2,
            }
        }

        fn account(name: &str, live: Option<LiveUsage>) -> PerAccount {
            PerAccount {
                account: crate::accounts::Account {
                    name: name.into(),
                    dir: std::path::PathBuf::new(),
                    token_source: Default::default(),
                },
                agg: Default::default(),
                live,
                live_sessions: Vec::new(),
                price_by_session: Default::default(),
            }
        }

        /// The two accounts from the bug report: `priv` has weekly +
        /// fable and extra usage switched off, `work` has 5h + weekly.
        fn report_rows() -> Vec<CompactAccount> {
            vec![
                CompactAccount {
                    name: "priv".into(),
                    active: 1,
                    marker: None,
                    pcts: [None, Some(41.0), Some(78.0), None],
                },
                CompactAccount {
                    name: "work".into(),
                    active: 0,
                    marker: None,
                    pcts: [Some(0.0), Some(35.0), None, None],
                },
            ]
        }

        fn draw(width: u16, rows: &[CompactAccount]) -> Vec<String> {
            let mut t = Terminal::new(TestBackend::new(width, rows.len() as u16)).unwrap();
            t.draw(|f| render_compact_accounts(f, f.area(), rows))
                .unwrap();
            buffer_lines(&t)
        }

        fn buffer_lines(t: &Terminal<TestBackend>) -> Vec<String> {
            let buf = t.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect()
        }

        /// Char column of `needle` in `line`, or `None`.
        fn col(line: &str, needle: &str) -> Option<usize> {
            line.find(needle).map(|b| line[..b].chars().count())
        }

        #[test]
        fn layout_shrinks_bars_then_drops_them_then_drops_slots() {
            let all = [true; 4];
            // prefix 10; four slots of gap 3 + (bar + 8).
            assert_eq!(compact_layout(10, all, 200).bar, 10);
            assert_eq!(
                compact_layout(10, all, 10 + 4 * 21),
                CompactLayout {
                    bar: 10,
                    slots: all
                }
            );
            assert_eq!(compact_layout(10, all, 10 + 4 * 21 - 1).bar, 6);
            assert_eq!(compact_layout(10, all, 10 + 4 * 17 - 1).bar, 4);
            assert_eq!(
                compact_layout(10, all, 10 + 4 * 15 - 1),
                CompactLayout { bar: 0, slots: all }
            );
            // Bars gone; next ex is dropped, then fb.
            assert_eq!(
                compact_layout(10, all, 10 + 4 * 10 - 1),
                CompactLayout {
                    bar: 0,
                    slots: [true, true, true, false]
                }
            );
            assert_eq!(
                compact_layout(10, all, 10 + 3 * 10 - 1),
                CompactLayout {
                    bar: 0,
                    slots: [true, true, false, false]
                }
            );
            assert_eq!(compact_layout(10, all, 5).slots, [false; 4]);
        }

        #[test]
        fn absent_slots_are_never_laid_out() {
            let l = compact_layout(10, [false, true, true, false], 200);
            assert_eq!(
                l,
                CompactLayout {
                    bar: 10,
                    slots: [false, true, true, false]
                }
            );
        }

        #[test]
        fn slots_line_up_across_accounts_with_different_limits() {
            let lines = draw(83, &report_rows());
            let (p, w) = (&lines[0], &lines[1]);
            // The weekly slot sits in the same column on both rows even
            // though only `work` has a 5h window.
            assert_eq!(col(p, "wk "), col(w, "wk "));
            assert_eq!(col(p, "41%"), col(w, "35%"));
            // `priv` gets blank space in the 5h slot, `work` in fb.
            assert!(!p.contains("5h") && !p.contains("n/a"));
            assert!(col(w, "5h ").unwrap() < col(w, "wk ").unwrap());
            assert!(!w.contains("fb") && !w.contains("n/a"));
            // Live dot, no brackets, no dollars.
            assert!(p.starts_with("priv ● 1"));
            assert!(w.starts_with("work ○"));
            assert!(!p.contains('$') && !p.contains('['));
        }

        #[test]
        fn no_token_is_clipped_at_any_width() {
            let rows = vec![
                CompactAccount {
                    name: "personal".into(),
                    active: 12,
                    marker: Some(("12m ago".into(), Color::Yellow)),
                    pcts: [Some(5.0), Some(41.0), Some(78.0), Some(100.0)],
                },
                CompactAccount {
                    name: "w".into(),
                    active: 0,
                    marker: None,
                    pcts: [None, Some(35.0), None, Some(2.0)],
                },
            ];
            for width in 20..=110u16 {
                for line in draw(width, &rows) {
                    let line = line.trim_end();
                    let labels = ["5h ", "wk ", "fb ", "ex "]
                        .iter()
                        .filter(|l| line.contains(*l))
                        .count();
                    let pcts = line.matches('%').count();
                    assert_eq!(labels, pcts, "width {width}: {line:?}");
                    assert!(
                        pcts == 0 || line.ends_with('%'),
                        "width {width}: clipped {line:?}"
                    );
                }
            }
        }

        #[test]
        fn stale_marker_only_when_not_fresh() {
            let mut fresh = live(0);
            fresh.seven_day = window(20.0);
            let mut stale = live(30 * 86_400);
            stale.seven_day = window(20.0);
            assert!(
                CompactAccount::from_account(&account("a", Some(fresh.clone())))
                    .marker
                    .is_none()
            );
            let (text, color) = CompactAccount::from_account(&account("b", Some(stale)))
                .marker
                .unwrap();
            assert_eq!((text.as_str(), color), ("720h ago", Color::Red));
            let (text, _) = CompactAccount::from_account(&account("c", None))
                .marker
                .unwrap();
            assert_eq!(text, "no data");

            // All fresh: no age anywhere and no column reserved for one.
            let rows = vec![CompactAccount::from_account(&account("a", Some(fresh)))];
            assert_eq!(CompactColumns::of(&rows).marker, 0);
            assert!(!draw(80, &rows)[0].contains("ago"));
        }

        #[test]
        fn limits_come_from_live_usage_in_slot_order() {
            let mut lu = live(0);
            lu.five_hour = window(12.4);
            lu.seven_day = window(50.0);
            lu.limits = vec![fable(90.0)];
            lu.extra_usage = Some(ExtraUsage {
                is_enabled: false,
                utilization: Some(3.0),
                ..Default::default()
            });
            let row = CompactAccount::from_account(&account("a", Some(lu.clone())));
            assert_eq!(row.pcts, [Some(12.4), Some(50.0), Some(90.0), None]);
            lu.extra_usage.as_mut().unwrap().is_enabled = true;
            let row = CompactAccount::from_account(&account("a", Some(lu)));
            assert_eq!(row.pcts[3], Some(3.0));
        }

        #[test]
        fn compact_panel_keeps_its_title_and_border() {
            let mut lu = live(0);
            lu.seven_day = window(41.0);
            let pa = account("priv", Some(lu));
            let mut t = Terminal::new(TestBackend::new(60, 3)).unwrap();
            t.draw(|f| render_account_stack(f, Rect::new(0, 0, 60, 3), &[&pa], true))
                .unwrap();
            let lines = buffer_lines(&t);
            assert!(lines[0].starts_with("┌Accounts (1 account)"));
            assert!(lines[1].starts_with("│priv ○"));
            assert!(lines[1].contains("wk ▰▰▰▰▱▱▱▱▱▱  41%"));
        }
    }

    #[test]
    fn group_bounds_spans_adjacent_rows_of_one_project() {
        let v = fixture();
        let s = refs(&v);
        assert_eq!(group_bounds(&s, 0), (0, 4));
        assert_eq!(group_bounds(&s, 2), (0, 4));
        assert_eq!(group_bounds(&s, 5), (4, 6));
        assert_eq!(group_bounds(&s, 6), (6, 7));
    }

    #[test]
    fn nothing_folded_every_row_is_its_own_stop() {
        let v = fixture();
        let s = refs(&v);
        let owner = display_owner(&s, &Collapse::default());
        assert_eq!(owner, vec![0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(nav_stops(&owner), vec![0, 1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn folded_group_collapses_to_its_first_row() {
        let v = fixture();
        let s = refs(&v);
        let owner = display_owner(&s, &folded_projects(&["alpha"]));
        assert_eq!(owner, vec![0, 0, 0, 0, 4, 5, 6]);
        assert_eq!(nav_stops(&owner), vec![0, 4, 5, 6]);
    }

    #[test]
    fn folded_subagents_map_to_their_parent() {
        let v = fixture();
        let s = refs(&v);
        let mut c = Collapse::default();
        c.subagents.insert(("acct".into(), "s1".into()));
        let owner = display_owner(&s, &c);
        assert_eq!(owner, vec![0, 0, 0, 3, 4, 5, 6]);
        assert_eq!(nav_stops(&owner), vec![0, 3, 4, 5, 6]);
    }

    #[test]
    fn subagent_fold_is_keyed_by_account_too() {
        let mut v = fixture();
        v[0].account_name = "other".into();
        let s = refs(&v);
        let mut c = Collapse::default();
        c.subagents.insert(("acct".into(), "s1".into()));
        // The sub-agents belong to acct/s1, but the session row above
        // them is other/s1 — nothing folds.
        assert_eq!(display_owner(&s, &c), vec![0, 1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn orphan_subagents_stay_visible() {
        let v = vec![row("alpha", "s1", None), row("alpha", "a9", Some("gone"))];
        let s = refs(&v);
        let mut c = Collapse::default();
        c.subagents.insert(("acct".into(), "s1".into()));
        assert_eq!(display_owner(&s, &c), vec![0, 1]);
    }

    #[test]
    fn step_moves_between_stops_clamping_or_wrapping() {
        let stops = [0, 4, 5, 6];
        assert_eq!(step(&stops, 0, 1, false), 4);
        assert_eq!(step(&stops, 4, -1, false), 0);
        assert_eq!(step(&stops, 0, -1, false), 0);
        assert_eq!(step(&stops, 6, 1, false), 6);
        assert_eq!(step(&stops, 6, 1, true), 0);
        assert_eq!(step(&stops, 0, -1, true), 6);
        // Off a stop (stale index): snaps to the next stop first.
        assert_eq!(step(&stops, 2, 0, false), 4);
        assert_eq!(step(&stops, 99, 0, false), 6);
        assert_eq!(step(&[], 3, 1, true), 3);
    }

    #[test]
    fn toggle_group_moves_selection_to_header_and_back() {
        let v = fixture();
        let s = refs(&v);
        let mut c = Collapse::default();
        let sel = toggle_group(&s, &mut c, 3);
        assert_eq!(sel, 0, "folding parks the cursor on the group header");
        assert!(on_folded_header(&s, &c, sel));
        let sel = toggle_group(&s, &mut c, sel);
        assert_eq!(sel, 0);
        assert!(c.projects.is_empty());
        assert!(!on_folded_header(&s, &c, sel));
    }

    #[test]
    fn fold_collapses_subagents_before_the_group() {
        let v = fixture();
        let s = refs(&v);
        let mut c = Collapse::default();
        // On a sub-agent: folds its parent's agents, cursor to parent.
        assert_eq!(fold(&s, &mut c, 2), 0);
        assert!(c.subagents.contains(&("acct".into(), "s1".into())));
        assert!(c.projects.is_empty());
        // Again on the parent: agents already folded → fold the group.
        assert_eq!(fold(&s, &mut c, 0), 0);
        assert!(c.projects.contains("alpha"));
        // On the folded header: nothing further to fold.
        assert_eq!(fold(&s, &mut c, 0), 0);
    }

    #[test]
    fn fold_on_session_without_agents_folds_group() {
        let v = fixture();
        let s = refs(&v);
        let mut c = Collapse::default();
        assert_eq!(fold(&s, &mut c, 3), 0);
        assert!(c.projects.contains("alpha"));
        assert!(c.subagents.is_empty());
    }

    #[test]
    fn unfold_expands_group_then_subagents() {
        let v = fixture();
        let s = refs(&v);
        let mut c = folded_projects(&["alpha"]);
        c.subagents.insert(("acct".into(), "s1".into()));
        assert_eq!(unfold(&s, &mut c, 0), 0);
        assert!(c.projects.is_empty());
        assert!(
            !c.subagents.is_empty(),
            "one level at a time: agents stay folded"
        );
        assert_eq!(unfold(&s, &mut c, 0), 0);
        assert!(c.subagents.is_empty());
    }

    #[test]
    fn toggle_all_folds_everything_then_clears() {
        let v = fixture();
        let s = refs(&v);
        let mut c = folded_projects(&["beta", "long-gone"]);
        let sel = toggle_all_groups(&s, &mut c, 5);
        assert_eq!(sel, 4, "cursor lands on its own group's header");
        for p in ["alpha", "beta", "gamma"] {
            assert!(c.projects.contains(p));
        }
        assert_eq!(nav_stops(&display_owner(&s, &c)), vec![0, 4, 6]);
        let sel = toggle_all_groups(&s, &mut c, sel);
        assert_eq!(sel, 4);
        assert!(c.projects.is_empty(), "stale entries are dropped too");
    }
}
