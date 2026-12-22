//! Status-line renderer + background watcher (multi-account).
//!
//! [`render_status`] builds the one-line ANSI-coloured string shown in
//! Claude Code's `statusLine`, scoped to whichever account owns the
//! active transcript. It composes up to three segments:
//!
//! - 5h window (live if available, local estimate otherwise) + reset time;
//!   the weekly window when the plan has no 5h window (Ultra); the
//!   in a Fable session, a compact Fable weekly meter after the reset
//!   (`· Fable 42%`), or the full Fable meter on plans with no 5h window.
//! - Active-extra-usage segment (promotes itself to leading position
//!   and hides the 5h % once the current 5h window is at its cap).
//! - Per-session context (`ctx N%`) when a transcript is in scope.
//!
//! When more than one account is configured the line is prefixed with
//! the account name in brackets, e.g. `[priv] 5h …`.
//!
//! [`run_forever`] is the `watch` subcommand: it subscribes to JSONL
//! change events under every account's `projects/` dir, debounces to
//! at most one write per 500 ms, heartbeats every 15 s, and atomically
//! renames `status-<slug>.txt.tmp` → `status-<slug>.txt`. A single
//! `status.txt` mirror of the most-recently-modified account is kept
//! for back-compat with existing statusLine hooks.

use crate::accounts::{self, Account};
use crate::debug_log::{LogKind, LogOrigin};
use crate::live_usage;
use crate::stats;
use crate::update;
use anyhow::Result;
use chrono::{DateTime, Local, Utc};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::mpsc::{channel, Sender};
use std::time::{Duration, Instant};

/// 5h cap in tokens. Overridable via env var to match your plan.
/// Defaults to Max 5× (~11.5M tokens — calibrated against Claude Code's /usage display).
/// Pro ≈ 2.3M, Max 20× ≈ 46M.
const DEFAULT_5H_CAP_TOKENS: u64 = 11_500_000;

pub(crate) fn five_h_cap_tokens() -> u64 {
    std::env::var("MEWXI_5H_CAP_TOKENS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&v: &u64| v > 0)
        .unwrap_or(DEFAULT_5H_CAP_TOKENS)
}

pub(crate) fn fmt_tokens_compact(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.0}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Current-context token count; `~` marks a post-compaction estimate (see
/// [`stats::SessionContext::estimated`]).
pub(crate) fn fmt_ctx_tokens(sc: &stats::SessionContext) -> String {
    let mark = if sc.estimated { "~" } else { "" };
    format!("{mark}{}", fmt_tokens_compact(sc.current))
}

/// Compact a model's `display_name` for the statusline. Claude Code now
/// sends verbose labels like `Opus 4.8 (1M context)`; we shorten the
/// extended-context parenthetical to a bracketed `[1M]` so the segment
/// stays narrow (`Opus 4.8 [1M]`). Families that are natively 1M (Fable,
/// Opus 4.8+) drop the parenthetical entirely — the badge would be noise.
pub(crate) fn compact_model_name(name: &str) -> String {
    let Some(idx) = name.find(" (1M context)") else {
        return name.to_string();
    };
    let rest = &name[idx + " (1M context)".len()..];
    if crate::stats::native_1m_context(name) {
        format!("{}{rest}", &name[..idx])
    } else {
        format!("{} [1M]{rest}", &name[..idx])
    }
}

/// Optional per-session metadata Claude Code passes to `mewxi status`
/// on stdin (the "Status" hook payload). Every field is absent when the
/// line is rendered by the watcher (no stdin) or seeded during setup.
#[derive(Default, Clone, Copy)]
pub struct SessionMeta<'a> {
    /// `model.id` — the configured alias (may contain `[1m]`). Drives
    /// the context-window cap heuristic.
    pub model_alias: Option<&'a str>,
    /// `model.display_name` — short human label, e.g. "Opus".
    pub model_display: Option<&'a str>,
    /// `thinking.enabled` — whether extended thinking is on this turn.
    pub thinking_enabled: bool,
    /// `effort.level` — reasoning effort: low|medium|high|xhigh|max.
    pub effort_level: Option<&'a str>,
    /// `workspace.current_dir` (fallback `cwd`) — the session's working
    /// directory. Drives the git_dirty block.
    pub cwd: Option<&'a Path>,
}

/// Render the current usage as an ANSI-colored one-liner for Claude
/// Code's statusLine. Picks the account that owns `transcript_path`;
/// falls back to the configured default. When more than one account is
/// known, the line is prefixed with `[name]`.
pub fn render_status(
    transcript_path: Option<&Path>,
    meta: SessionMeta<'_>,
    no_live: bool,
) -> String {
    let view = match accounts::load_accounts() {
        Ok(v) => v,
        Err(e) => {
            crate::debug_log::log_event(
                LogOrigin::Statusline,
                LogKind::Error,
                &format!("accounts unavailable — {e}"),
            );
            return format!("\x1b[31mmewxi: {e}\x1b[0m");
        }
    };

    let account =
        match transcript_path.and_then(|p| accounts::account_for_transcript(&view.accounts, p)) {
            Some(a) => a,
            None => match view.pick(None) {
                Some(a) => a,
                None => return String::new(),
            },
        };

    render_status_for_account(
        account,
        view.accounts.len() > 1,
        transcript_path,
        meta,
        no_live,
    )
}

pub(crate) fn render_status_for_account(
    account: &Account,
    prefix_name: bool,
    transcript_path: Option<&Path>,
    meta: SessionMeta<'_>,
    no_live: bool,
) -> String {
    // The line is now composed from reorderable blocks loaded from disk
    // (built-in defaults + the user's `status_blocks_dir`), ordered by
    // `status_blocks` in `accounts.toml`. With no user config this is
    // byte-for-byte identical to the legacy renderer preserved as
    // `render_status_legacy` below — see the golden tests in this module.
    // The per-session persistence side effects (`mark_extended_context` /
    // `mark_session_effort`) now live in `statusline::engine::Ctx`.
    crate::statusline::compose(account, prefix_name, transcript_path, meta, no_live)
}

/// The legacy hardcoded renderer, kept only for the golden byte-identity
/// tests: it must produce exactly what the block-composed default set
/// does. Takes the aggregate + live usage as parameters (rather than
/// fetching) so a test can feed deterministic fixtures to both paths.
#[cfg(test)]
pub(crate) fn render_status_legacy(
    account: &Account,
    prefix_name: bool,
    transcript_path: Option<&Path>,
    meta: SessionMeta<'_>,
    agg: &stats::Aggregate,
    live: Option<&live_usage::LiveUsage>,
) -> String {
    let five_h_at_cap = live
        .and_then(|l| l.primary_window())
        .is_some_and(|(_, w)| w.utilization >= 100.0);

    let billing_extra = five_h_at_cap
        && live
            .and_then(|l| l.extra_usage.as_ref())
            .filter(|e| e.is_enabled)
            .and_then(|e| e.used_credits)
            .is_some_and(|c| c > 0.0);

    let (five_h_segment, mut reset_segment) = if billing_extra {
        (String::new(), five_h_reset_from_live(live))
    } else {
        match limit_from_live(live, &meta) {
            Some((seg, reset)) => (seg, reset),
            None => local_five_h_segment(agg),
        }
    };
    reset_segment.push_str(&fable_suffix(live, &meta));

    let extra_segment = if billing_extra {
        live.and_then(|l| l.extra_usage.as_ref())
            .map(|e| {
                let used = e.used_credits.unwrap_or(0.0) / 100.0;
                let limit = e.monthly_limit.unwrap_or(0.0) / 100.0;
                let pct = e.utilization.unwrap_or(0.0);
                let color = pct_color(pct);
                let sym = currency_symbol(e.currency.as_deref());
                format!(
                    "\x1b[36mextra\x1b[0m \x1b[{c}m{p:.1}%\x1b[0m \x1b[90m({sym}{:.2}/{sym}{:.2})\x1b[0m",
                    used,
                    limit,
                    c = color,
                    p = pct,
                )
            })
            .unwrap_or_default()
    } else {
        String::new()
    };

    let session_id = transcript_path
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .map(str::to_string);
    let ctx_segment = transcript_path
        .and_then(stats::current_context_from_transcript)
        .map(|sc| {
            let cap = stats::context_cap_for(
                &sc.model,
                sc.max_observed,
                meta.model_alias,
                account,
                session_id.as_deref(),
            );
            let pct = (sc.current as f64 / cap as f64 * 100.0).min(999.0);
            let color = if pct >= 85.0 {
                "31"
            } else if pct >= 60.0 {
                "33"
            } else {
                "32"
            };
            format!(
                " \x1b[90m|\x1b[0m \x1b[36mctx\x1b[0m \x1b[{c}m{p:.0}%\x1b[0m ({}/{})",
                fmt_ctx_tokens(&sc),
                fmt_tokens_compact(cap),
                c = color,
                p = pct
            )
        })
        .unwrap_or_default();

    let prefix = if prefix_name {
        format!("\x1b[35m[{}]\x1b[0m ", account.name)
    } else {
        String::new()
    };

    let model_segment = match meta.model_display {
        Some(name) if !name.is_empty() => {
            let name = compact_model_name(name);
            let think = if meta.thinking_enabled {
                let lvl = meta.effort_level.filter(|s| !s.is_empty()).unwrap_or("on");
                format!(" \x1b[90m·\x1b[0m \x1b[35mthink:{lvl}\x1b[0m")
            } else {
                String::new()
            };
            format!("\x1b[36m{name}\x1b[0m{think} \x1b[90m|\x1b[0m ")
        }
        _ => String::new(),
    };

    let update_segment = crate::update::statusline_segment().unwrap_or_default();

    let hint_segment = if crate::setup::setup_incomplete() {
        "\x1b[33m⚠ mewxi: setup incomplete — open mewxi\x1b[0m \x1b[90m|\x1b[0m ".to_string()
    } else {
        String::new()
    };

    if billing_extra {
        format!("{hint_segment}{update_segment}{prefix}{model_segment}{extra_segment}{reset_segment}{ctx_segment}")
    } else {
        format!("{hint_segment}{update_segment}{prefix}{model_segment}{five_h_segment}{reset_segment}{ctx_segment}")
    }
}

pub(crate) fn currency_symbol(code: Option<&str>) -> &'static str {
    match code.map(|s| s.to_ascii_uppercase()).as_deref() {
        Some("USD") => "$",
        Some("EUR") => "€",
        Some("GBP") => "£",
        Some("JPY") => "¥",
        _ => "$",
    }
}

pub(crate) fn pct_color(pct: f64) -> &'static str {
    if pct >= 85.0 {
        "31"
    } else if pct >= 60.0 {
        "33"
    } else {
        "32"
    }
}

pub(crate) fn five_h_from_live(live: Option<&live_usage::LiveUsage>) -> Option<(String, String)> {
    let l = live?;
    let (label, w) = l.primary_window()?;
    Some(live_meter(l, label, w.utilization, w.resets_at))
}

/// True when the session's model (`model.id` or `model.display_name`
/// from the statusLine payload) is a Fable model, case-insensitive.
pub(crate) fn is_fable_session(meta: &SessionMeta<'_>) -> bool {
    [meta.model_alias, meta.model_display]
        .into_iter()
        .flatten()
        .any(|s| s.to_ascii_lowercase().contains("fable"))
}

/// Window label for a scoped limit's `kind`, matching the plan meters'
/// labels: `5h` for five-hour kinds, `week` otherwise (`weekly_scoped`,
/// the only kind the endpoint sends for Fable today).
fn limit_window_label(kind: &str) -> &'static str {
    let k = kind.to_ascii_lowercase();
    if k.starts_with("five_hour") || k.starts_with("5h") {
        "5h"
    } else {
        "week"
    }
}

/// The Fable-scoped limit as a full `(meter, reset)` pair, styled like
/// [`five_h_from_live`] and labelled by its window, e.g. `week 41.5%
/// (live)`. `None` when the live data carries no Fable entry.
pub(crate) fn fable_from_live(live: Option<&live_usage::LiveUsage>) -> Option<(String, String)> {
    let l = live?;
    let f = l.fable_limit()?;
    Some(live_meter(
        l,
        limit_window_label(&f.kind),
        f.percent,
        f.resets_at,
    ))
}

/// The Fable-scoped limit as a compact trailing meter, e.g. ` · Fable 42%`
/// (`Fable` label + rounded, threshold-coloured percentage; no tag, no
/// reset).
/// `None` when the live data carries no Fable entry.
pub(crate) fn fable_small_from_live(live: Option<&live_usage::LiveUsage>) -> Option<String> {
    let f = live?.fable_limit()?;
    Some(format!(
        " \x1b[90m·\x1b[0m \x1b[36mFable\x1b[0m \x1b[{c}m{p:.0}%\x1b[0m",
        c = pct_color(f.percent),
        p = f.percent,
    ))
}

/// The live limit meter for this session. A Fable session on a plan with
/// no 5h window (Ultra-style) shows the Fable-scoped limit as the full
/// meter when the data has one; everything else gets the plan's primary
/// window ([`five_h_from_live`]).
pub(crate) fn limit_from_live(
    live: Option<&live_usage::LiveUsage>,
    meta: &SessionMeta<'_>,
) -> Option<(String, String)> {
    if is_fable_session(meta) && live.is_some_and(|l| l.has_no_five_hour_window()) {
        if let Some(seg) = fable_from_live(live) {
            return Some(seg);
        }
    }
    five_h_from_live(live)
}

/// Compact Fable meter appended after the reset run, for a Fable session
/// on a plan that has a 5h window (lower tiers): the full 5h meter stays
/// the main part and the Fable limit rides along small. Empty otherwise.
pub(crate) fn fable_suffix(live: Option<&live_usage::LiveUsage>, meta: &SessionMeta<'_>) -> String {
    if !is_fable_session(meta) || !live.is_some_and(|l| l.five_hour.is_some()) {
        return String::new();
    }
    fable_small_from_live(live).unwrap_or_default()
}

/// Shared `label N.N% (live|stale Nm)` meter + reset run for live data.
fn live_meter(
    l: &live_usage::LiveUsage,
    label: &str,
    pct: f64,
    resets_at: Option<DateTime<Utc>>,
) -> (String, String) {
    let color = pct_color(pct);
    let tag = if l.is_stale() {
        format!(" \x1b[90m(stale {}m)\x1b[0m", l.age_seconds() / 60)
    } else {
        " \x1b[90m(live)\x1b[0m".to_string()
    };
    let seg = format!(
        "\x1b[36m{label}\x1b[0m \x1b[{c}m{p:.1}%\x1b[0m{tag}",
        c = color,
        p = pct,
        tag = tag,
    );
    (seg, format_reset(resets_at))
}

pub(crate) fn five_h_reset_from_live(live: Option<&live_usage::LiveUsage>) -> String {
    live.and_then(|l| l.primary_window())
        .map(|(_, w)| format_reset(w.resets_at))
        .unwrap_or_default()
}

pub(crate) fn format_reset(resets_at: Option<DateTime<Utc>>) -> String {
    resets_at
        .map(|t| {
            let local = t.with_timezone(&Local);
            let remaining = (t - Utc::now()).num_minutes().max(0);
            // Weekly resets are days out: show the weekday and d/h left.
            let (when, left) = if remaining >= 24 * 60 {
                (
                    local.format("%a %H:%M").to_string(),
                    format!("{}d {}h", remaining / 1440, remaining % 1440 / 60),
                )
            } else {
                (local.format("%H:%M").to_string(), format!("{remaining}m"))
            };
            format!(" \x1b[90m→\x1b[0m reset \x1b[33m{when}\x1b[0m \x1b[90m({left})\x1b[0m")
        })
        .unwrap_or_default()
}

/// Local-JSONL fallback: compute 5h usage from transcripts + a token cap.
pub(crate) fn local_five_h_segment(agg: &stats::Aggregate) -> (String, String) {
    let five_h_tokens = agg.rolling_5h.total_tokens();
    let cap = five_h_cap_tokens();
    let pct = (five_h_tokens as f64 / cap as f64 * 100.0).min(999.0);
    let color = pct_color(pct);
    let over_suffix = if five_h_tokens > cap {
        let extra = stats::overage_cost_usd(&agg.five_h_records, cap);
        format!(" \x1b[31m+${:.2} extra\x1b[0m", extra)
    } else {
        String::new()
    };
    let seg = format!(
        "\x1b[36m5h\x1b[0m \x1b[{c}m{p:.0}%\x1b[0m ({}/{}) \x1b[90m(est)\x1b[0m{over_suffix}",
        fmt_tokens_compact(five_h_tokens),
        fmt_tokens_compact(cap),
        c = color,
        p = pct
    );
    (seg, format_reset(agg.five_h_resets_at))
}

/// Last path component, for log messages (full paths are too noisy for
/// the on-screen logs panel).
fn basename(path: &Path) -> std::borrow::Cow<'_, str> {
    path.file_name()
        .map(|s| s.to_string_lossy())
        .unwrap_or_else(|| path.to_string_lossy())
}

fn write_status_cache(path: &Path, line: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("txt.tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(line.as_bytes())?;
        f.sync_data().ok();
    }
    fs::rename(&tmp, path)?;
    crate::debug_log::log_event(
        LogOrigin::Statusline,
        LogKind::FileWrite,
        &format!("wrote {}", basename(path)),
    );
    Ok(())
}

/// Render and persist `status-<slug>.txt` for `account`, plus update the
/// `status.txt` mirror so single-statusLine deployments still get the
/// most-recently-modified account.
fn write_account_status(account: &Account, prefix_name: bool, no_live: bool) {
    let line =
        render_status_for_account(account, prefix_name, None, SessionMeta::default(), no_live);
    if let Some(p) = stats::status_cache_path_for(account) {
        if let Err(e) = write_status_cache(&p, &line) {
            crate::debug_log::log_event(
                LogOrigin::Statusline,
                LogKind::Error,
                &format!("{} write failed — {e}", basename(&p)),
            );
        }
    }
    if let Some(mirror) = stats::status_cache_path_mirror() {
        if let Err(e) = write_status_cache(&mirror, &line) {
            crate::debug_log::log_event(
                LogOrigin::Statusline,
                LogKind::Error,
                &format!("{} write failed — {e}", basename(&mirror)),
            );
        }
    }
}

/// Run forever: watch every discovered account's `projects/` and
/// rewrite its status cache on every JSONL change. One watcher thread
/// per account; the main thread heartbeats every 15 s.
pub fn run_forever(no_live: bool) -> Result<()> {
    let view = accounts::load_accounts()?;
    let prefix_name = view.accounts.len() > 1;
    crate::debug_log::log_event(
        LogOrigin::Statusline,
        LogKind::Info,
        &format!("watcher started · {} accounts", view.accounts.len()),
    );

    // Seed once so statusLine has something to show immediately.
    for account in &view.accounts {
        fs::create_dir_all(account.projects_dir()).ok();
        write_account_status(account, prefix_name, no_live);
    }

    // mpsc channel for cross-thread "this account is dirty" pings.
    let (dirty_tx, dirty_rx) = channel::<String>();
    let mut watchers: Vec<RecommendedWatcher> = Vec::new();
    for account in &view.accounts {
        let dir = account.projects_dir();
        if !dir.exists() {
            continue;
        }
        let acct_name = account.name.clone();
        let tx: Sender<String> = dirty_tx.clone();
        let mut watcher: RecommendedWatcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                if let Ok(ev) = res {
                    if ev
                        .paths
                        .iter()
                        .any(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
                    {
                        let _ = tx.send(acct_name.clone());
                    }
                }
            })?;
        watcher.watch(&dir, RecursiveMode::Recursive)?;
        crate::debug_log::log_event(
            LogOrigin::Statusline,
            LogKind::Info,
            &format!("subscribed to transcripts · {}", account.name),
        );
        watchers.push(watcher);
    }
    drop(dirty_tx);

    let mut dirty: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut last_write_by_account: std::collections::HashMap<String, Instant> =
        std::collections::HashMap::new();
    let mut last_heartbeat = Instant::now();
    // Keep the update-check cache warm so the statusLine notice stays
    // honest even when the TUI is never opened. refresh_cache_async is
    // a no-op while the cache is fresh; the Instant gate just stops us
    // re-spawning a checker thread every 6h-heartbeat when the check
    // itself keeps failing (offline, ssh agent absent in launchd, …).
    update::refresh_cache_async();
    let mut last_update_refresh = Instant::now();

    loop {
        match dirty_rx.recv_timeout(Duration::from_secs(1)) {
            Ok(name) => {
                dirty.insert(name);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
        // Drain remaining pings.
        while let Ok(name) = dirty_rx.try_recv() {
            dirty.insert(name);
        }

        // Per-account debounce: write only if >500ms since the last write
        // for that account.
        let mut wrote_any = false;
        if !dirty.is_empty() {
            let drained: Vec<String> = dirty.drain().collect();
            for name in drained {
                let Some(account) = view.accounts.iter().find(|a| a.name == name) else {
                    continue;
                };
                let recent = last_write_by_account
                    .get(&name)
                    .map(|t| t.elapsed() < Duration::from_millis(500))
                    .unwrap_or(false);
                if recent {
                    dirty.insert(name);
                    continue;
                }
                write_account_status(account, prefix_name, no_live);
                last_write_by_account.insert(name, Instant::now());
                wrote_any = true;
            }
        }

        // Heartbeat: at least one full pass every 15s so stale caches and
        // reset-time labels stay current even when no JSONL events fire.
        if last_heartbeat.elapsed() > Duration::from_secs(15) {
            for account in &view.accounts {
                write_account_status(account, prefix_name, no_live);
                last_write_by_account.insert(account.name.clone(), Instant::now());
            }
            last_heartbeat = Instant::now();
            wrote_any = true;
        }

        // Nudge the update cache once a minute; refresh_cache_async
        // itself enforces the configured `update_interval` (15m–24h)
        // via cache freshness, so this only bounds how often the
        // config + cache files get re-read.
        if last_update_refresh.elapsed() > Duration::from_secs(60) {
            update::refresh_cache_async();
            last_update_refresh = Instant::now();
        }

        // Restore caches that were manually deleted.
        if !wrote_any {
            let mut missing: Vec<&Account> = Vec::new();
            for account in &view.accounts {
                let Some(p) = stats::status_cache_path_for(account) else {
                    continue;
                };
                if !p.exists() {
                    missing.push(account);
                }
            }
            for account in missing {
                write_account_status(account, prefix_name, no_live);
                last_write_by_account.insert(account.name.clone(), Instant::now());
            }
            if let Some(mirror) = stats::status_cache_path_mirror() {
                if !mirror.exists() {
                    if let Some(first) = view.accounts.first() {
                        write_account_status(first, prefix_name, no_live);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Golden byte-identity tests: the block-composed default set must render
/// exactly what the legacy hardcoded renderer produced. We compare the two
/// implementations against the *same* fixed `(agg, live)` inputs, so any
/// environment-dependent segments (the update notice, the setup-incomplete
/// hint) appear identically on both sides and cancel out — the assertion
/// is "new == old", never "new == a frozen string".
#[cfg(test)]
mod golden_tests {
    use super::*;
    use crate::accounts::{Account, TokenSource};
    use crate::live_usage::{ExtraUsage, LiveUsage, WindowUsage};
    use chrono::Duration as ChronoDuration;

    fn account() -> (tempfile::TempDir, Account) {
        let tmp = tempfile::TempDir::new().unwrap();
        let account = Account {
            name: "priv".into(),
            dir: tmp.path().to_path_buf(),
            token_source: TokenSource::default(),
        };
        (tmp, account)
    }

    fn live_with(five: Option<WindowUsage>, extra: Option<ExtraUsage>) -> LiveUsage {
        LiveUsage {
            five_hour: five,
            seven_day: None,
            extra_usage: extra,
            limits: Vec::new(),
            fetched_at: Utc::now(),
            cache_schema_version: crate::live_usage::CACHE_SCHEMA_VERSION,
        }
    }

    /// Assert the block-composed default equals the legacy renderer for
    /// identical inputs.
    fn assert_identical(
        account: &Account,
        prefix: bool,
        transcript: Option<&Path>,
        meta: SessionMeta<'_>,
        agg: &stats::Aggregate,
        live: Option<&LiveUsage>,
    ) {
        let legacy = render_status_legacy(account, prefix, transcript, meta, agg, live);
        let composed = crate::statusline::compose_default_from_data(
            account, prefix, transcript, meta, agg, live,
        );
        assert_eq!(composed, legacy);
    }

    #[test]
    fn live_window_with_model_reset_and_prefix() {
        let (_tmp, account) = account();
        let agg = stats::Aggregate::default();
        let live = live_with(
            Some(WindowUsage {
                utilization: 12.34,
                resets_at: Some(Utc::now() + ChronoDuration::hours(3)),
            }),
            None,
        );
        let meta = SessionMeta {
            model_alias: None,
            model_display: Some("Opus 4.8 (1M context)"),
            thinking_enabled: true,
            effort_level: Some("high"),
            cwd: None,
        };
        assert_identical(&account, true, None, meta, &agg, Some(&live));
    }

    #[test]
    fn no_five_hour_window_shows_weekly() {
        // Ultra: the endpoint sends `five_hour: null`, only `seven_day`.
        let (_tmp, account) = account();
        let agg = stats::Aggregate::default();
        let mut live = live_with(None, None);
        live.seven_day = Some(WindowUsage {
            utilization: 3.0,
            resets_at: Some(Utc::now() + ChronoDuration::hours(5 * 24 + 2)),
        });
        assert_identical(
            &account,
            false,
            None,
            SessionMeta::default(),
            &agg,
            Some(&live),
        );
        let out = crate::statusline::compose_default_from_data(
            &account,
            false,
            None,
            SessionMeta::default(),
            &agg,
            Some(&live),
        );
        assert!(out.contains("week\x1b[0m \x1b[32m3.0%"), "{out:?}");
        assert!(
            out.contains("(5d 1h)") || out.contains("(5d 2h)"),
            "{out:?}"
        );
        assert!(!out.contains("5h") && !out.contains("(est)"), "{out:?}");
    }

    #[test]
    fn local_estimate_fallback_no_live() {
        let (_tmp, account) = account();
        let agg = stats::Aggregate::default();
        assert_identical(&account, false, None, SessionMeta::default(), &agg, None);
    }

    #[test]
    fn billing_extra_promotes_extra_and_hides_5h() {
        let (_tmp, account) = account();
        let agg = stats::Aggregate::default();
        let extra = ExtraUsage {
            is_enabled: true,
            monthly_limit: Some(1000.0),
            used_credits: Some(420.0),
            utilization: Some(42.0),
            currency: Some("USD".into()),
        };
        let live = live_with(
            Some(WindowUsage {
                utilization: 100.0,
                resets_at: Some(Utc::now() + ChronoDuration::hours(1)),
            }),
            Some(extra),
        );
        assert_identical(
            &account,
            false,
            None,
            SessionMeta::default(),
            &agg,
            Some(&live),
        );
    }

    #[test]
    fn multi_account_prefix_with_estimate() {
        let (_tmp, account) = account();
        let agg = stats::Aggregate::default();
        assert_identical(&account, true, None, SessionMeta::default(), &agg, None);
    }

    #[test]
    fn ctx_after_compaction_is_marked_estimated() {
        let (tmp, account) = account();
        let agg = stats::Aggregate::default();
        let reply = r#"{"type":"assistant","message":{"model":"claude-opus-4-5","usage":{"input_tokens":353000}}}"#;
        let boundary = r#"{"type":"system","subtype":"compact_boundary","compactMetadata":{"postTokens":52061}}"#;
        let render = |name: &str, body: String| {
            let path = tmp.path().join(name);
            std::fs::write(&path, body).unwrap();
            let meta = SessionMeta::default();
            assert_identical(&account, false, Some(&path), meta, &agg, None);
            crate::statusline::compose_default_from_data(
                &account,
                false,
                Some(&path),
                meta,
                &agg,
                None,
            )
        };
        let before = render("before.jsonl", format!("{reply}\n"));
        assert!(before.contains("35%\x1b[0m (353k/1.0M)"), "{before:?}");
        let after = render("after.jsonl", format!("{reply}\n{boundary}\n"));
        assert!(after.contains("5%\x1b[0m (~52k/1.0M)"), "{after:?}");
    }

    #[test]
    fn no_model_live_window_only() {
        let (_tmp, account) = account();
        let agg = stats::Aggregate::default();
        let live = live_with(
            Some(WindowUsage {
                utilization: 73.5,
                resets_at: Some(Utc::now() + ChronoDuration::minutes(45)),
            }),
            None,
        );
        assert_identical(
            &account,
            false,
            None,
            SessionMeta::default(),
            &agg,
            Some(&live),
        );
    }

    fn fable_entry(pct: f64) -> crate::live_usage::LimitEntry {
        use crate::live_usage::{LimitEntry, LimitModel, LimitScope};
        LimitEntry {
            kind: "weekly_scoped".into(),
            percent: pct,
            resets_at: Some(Utc::now() + ChronoDuration::hours(3 * 24 + 5)),
            is_active: true,
            scope: Some(LimitScope {
                model: Some(LimitModel {
                    display_name: Some("Fable".into()),
                }),
            }),
        }
    }

    fn live_5h(pct: f64) -> LiveUsage {
        live_with(
            Some(WindowUsage {
                utilization: pct,
                resets_at: Some(Utc::now() + ChronoDuration::minutes(90)),
            }),
            None,
        )
    }

    fn fable_meta() -> SessionMeta<'static> {
        SessionMeta {
            model_alias: Some("claude-fable-5-2"),
            model_display: Some("Fable 5.2"),
            ..SessionMeta::default()
        }
    }

    #[test]
    fn fable_session_detected_by_id_or_display_name() {
        assert!(is_fable_session(&fable_meta()));
        assert!(is_fable_session(&SessionMeta {
            model_alias: Some("claude-FABLE-5"),
            ..SessionMeta::default()
        }));
        assert!(is_fable_session(&SessionMeta {
            model_display: Some("Fable"),
            ..SessionMeta::default()
        }));
        assert!(!is_fable_session(&SessionMeta {
            model_alias: Some("claude-opus-4-8[1m]"),
            model_display: Some("Opus 4.8 (1M context)"),
            ..SessionMeta::default()
        }));
        assert!(!is_fable_session(&SessionMeta::default()));
    }

    #[test]
    fn fable_session_on_lower_tier_keeps_5h_and_adds_small_fable() {
        let (_tmp, account) = account();
        let agg = stats::Aggregate::default();
        let mut live = live_5h(12.34);
        live.limits = vec![fable_entry(41.5)];
        let meta = fable_meta();
        assert_identical(&account, false, None, meta, &agg, Some(&live));
        let out = crate::statusline::compose_default_from_data(
            &account,
            false,
            None,
            meta,
            &agg,
            Some(&live),
        );
        // Full 5h meter + its own reset stay the main part, then the
        // compact Fable weekly meter: no tag, no reset, rounded percent.
        let (seg, reset) = five_h_from_live(Some(&live)).unwrap();
        let small = " \x1b[90m·\x1b[0m \x1b[36mFable\x1b[0m \x1b[32m42%\x1b[0m";
        assert_eq!(fable_suffix(Some(&live), &meta), small);
        assert!(
            out.contains(&format!("\x1b[90m|\x1b[0m {seg}{reset}{small}")),
            "{out:?}"
        );
        assert!(out.contains("\x1b[36m5h\x1b[0m \x1b[32m12.3%"), "{out:?}");
        assert!(!out.contains("41.5%") && !out.contains("(3d"), "{out:?}");
        assert!(!out.contains("fable\x1b"), "{out:?}");
    }

    #[test]
    fn fable_session_on_lower_tier_while_billing_extra_keeps_small_fable() {
        let (_tmp, account) = account();
        let agg = stats::Aggregate::default();
        let mut live = live_with(
            Some(WindowUsage {
                utilization: 100.0,
                resets_at: Some(Utc::now() + ChronoDuration::hours(1)),
            }),
            Some(ExtraUsage {
                is_enabled: true,
                monthly_limit: Some(1000.0),
                used_credits: Some(420.0),
                utilization: Some(42.0),
                currency: Some("USD".into()),
            }),
        );
        live.limits = vec![fable_entry(90.0)];
        let meta = fable_meta();
        assert_identical(&account, false, None, meta, &agg, Some(&live));
        let out = crate::statusline::compose_default_from_data(
            &account,
            false,
            None,
            meta,
            &agg,
            Some(&live),
        );
        assert!(out.contains("\x1b[36mextra\x1b[0m"), "{out:?}");
        assert!(
            out.ends_with(" \x1b[90m·\x1b[0m \x1b[36mFable\x1b[0m \x1b[31m90%\x1b[0m"),
            "{out:?}"
        );
    }

    #[test]
    fn fable_session_on_ultra_plan_shows_week_only() {
        // Ultra-style: `five_hour: null`, only `seven_day` + the Fable entry.
        let (_tmp, account) = account();
        let agg = stats::Aggregate::default();
        let mut live = live_with(None, None);
        live.seven_day = Some(WindowUsage {
            utilization: 3.0,
            resets_at: Some(Utc::now() + ChronoDuration::hours(5 * 24 + 2)),
        });
        live.limits = vec![fable_entry(41.5)];
        let meta = fable_meta();
        assert_identical(&account, false, None, meta, &agg, Some(&live));
        let out = crate::statusline::compose_default_from_data(
            &account,
            false,
            None,
            meta,
            &agg,
            Some(&live),
        );
        assert!(
            out.contains(
                "\x1b[90m|\x1b[0m \x1b[36mweek\x1b[0m \x1b[32m41.5%\x1b[0m \x1b[90m(live)"
            ),
            "{out:?}"
        );
        assert!(!out.contains("5h\x1b") && !out.contains("3.0%"), "{out:?}");
        // No compact suffix on Ultra-style plans.
        assert!(!out.contains("\x1b[90m·"), "{out:?}");
        assert_eq!(fable_suffix(Some(&live), &meta), "");
        assert!(
            out.contains("(3d 4h)") || out.contains("(3d 5h)"),
            "{out:?}"
        );
    }

    #[test]
    fn limit_window_label_from_kind() {
        assert_eq!(limit_window_label("weekly_scoped"), "week");
        assert_eq!(limit_window_label("five_hour_scoped"), "5h");
    }

    #[test]
    fn fable_session_without_fable_entry_falls_back() {
        let (_tmp, account) = account();
        let agg = stats::Aggregate::default();
        let live = live_5h(12.34);
        let fable = crate::statusline::compose_default_from_data(
            &account,
            false,
            None,
            fable_meta(),
            &agg,
            Some(&live),
        );
        assert!(!fable.contains("fable\x1b"), "{fable:?}");
        assert!(
            fable.contains("\x1b[36m5h\x1b[0m \x1b[32m12.3%"),
            "{fable:?}"
        );
        // Same as the meter part of the plain 5h line.
        let (seg, reset) = five_h_from_live(Some(&live)).unwrap();
        assert!(fable.contains(&format!("{seg}{reset}")), "{fable:?}");
        // No compact Fable meter without a Fable entry.
        assert!(!fable.contains("\x1b[90m·"), "{fable:?}");
    }

    #[test]
    fn non_fable_session_ignores_fable_entry() {
        let (_tmp, account) = account();
        let agg = stats::Aggregate::default();
        let mut live = live_5h(12.34);
        live.limits = vec![fable_entry(41.5)];
        let meta = SessionMeta {
            model_alias: Some("claude-opus-4-8"),
            model_display: Some("Opus 4.8"),
            ..SessionMeta::default()
        };
        assert_identical(&account, false, None, meta, &agg, Some(&live));
        let with_entry = crate::statusline::compose_default_from_data(
            &account,
            false,
            None,
            meta,
            &agg,
            Some(&live),
        );
        live.limits.clear();
        let without_entry = crate::statusline::compose_default_from_data(
            &account,
            false,
            None,
            meta,
            &agg,
            Some(&live),
        );
        assert_eq!(with_entry, without_entry);
        assert!(!with_entry.contains("fable\x1b"), "{with_entry:?}");
        assert_eq!(fable_suffix(Some(&live), &meta), "");
        // The watcher path (no model metadata) is unchanged too.
        let (seg, _) = limit_from_live(Some(&live), &SessionMeta::default()).unwrap();
        assert_eq!(Some(seg), five_h_from_live(Some(&live)).map(|(s, _)| s));
    }
}
