//! Account quota evaluation, freshness checking, tie-breaking, and rendering
//! shared between `agyc` and `agy-accounts select`.

use std::collections::HashMap;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::alias;
use crate::paths::Paths;
use crate::plan::{PlanConfig, PlanPolicy};
use crate::usage::{self, Record};

pub use crate::model::{
    ModelGroup, ResolvedModel, classify_model, is_interactive, resolve_model,
    resolve_model_override,
};
pub use crate::reservation::ReservationBook;
#[cfg(unix)]
pub use crate::reservation::ReservationBookSnap;

/// Usage snapshot cache validity window (20 minutes).
pub const CACHE_TTL_SECS: i64 = 20 * 60;
const CACHE_TTL_NANOS: i128 = (CACHE_TTL_SECS as i128) * 1_000_000_000;
/// Tolerance in percentage points for IEEE-754 representation error (e.g.
/// `0.3 * 100.0 - 20.0`), small enough never to loosen real fractional quotas.
const PCT_EPS: f64 = 1e-9;

type ResetSortKey = (u8, i128);

#[derive(Clone, Copy)]
struct EligibleRank {
    idx: usize,
    weekly: ResetSortKey,
    five_h: ResetSortKey,
    instances: usize,
    account: u32,
}

fn is_older_than_ttl(ts: Timestamp, now: Timestamp) -> bool {
    now.as_nanosecond().saturating_sub(ts.as_nanosecond()) > CACHE_TTL_NANOS
}

/// Whether a logged-in account with a valid plan needs an on-demand usage refresh
/// before selection can trust its snapshot.
pub fn needs_refresh(record: Option<&Record>, group: ModelGroup, now: Timestamp) -> bool {
    let Some(rec) = record else {
        return true;
    };
    if !rec.ok {
        return rec
            .polled_at
            .parse::<Timestamp>()
            .map_or(true, |t| is_older_than_ttl(t, now));
    }
    let Some(last_success) = rec
        .last_success_at
        .as_deref()
        .and_then(|s| s.parse::<Timestamp>().ok())
    else {
        return true;
    };
    if is_older_than_ttl(last_success, now) {
        return true;
    }
    let Some((weekly, five_h)) = group.extract_buckets(&rec.groups) else {
        return true;
    };
    for reset in [weekly.reset_time.as_deref(), five_h.reset_time.as_deref()]
        .into_iter()
        .flatten()
    {
        if let Ok(ts) = reset.parse::<Timestamp>()
            && ts <= now
            && last_success < ts
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct CandidateInput {
    pub account: u32,
    pub alias: Option<String>,
    pub logged_in: bool,
    pub plan_name: Option<String>,
    pub plan_policy: Option<PlanPolicy>,
    pub usage: Option<Record>,
    pub reserved_5h_pct: f64,
    pub running_instances: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    NoLoggedInAccounts,
    NoValidPlan,
    DataUnavailable,
    QuotaInsufficient,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SelectedAccount {
    pub account: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub plan: String,
    pub weekly_remaining_pct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_reset_time: Option<String>,
    pub five_h_remaining_pct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_h_reset_time: Option<String>,
    pub reserved_5h_pct: f64,
    pub available_5h_pct: f64,
    pub running_instances: usize,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CandidateEvaluation {
    pub account: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub logged_in: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_weekly_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_5h_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_remaining_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_reset_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_h_remaining_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_h_reset_time: Option<String>,
    pub reserved_5h_pct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_5h_pct: Option<f64>,
    pub running_instances: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at: Option<String>,
    pub eligible: bool,
    pub selected: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SelectionReport {
    pub model: String,
    pub model_source: String,
    pub group: ModelGroup,
    pub group_name: String,
    pub evaluated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<SelectedAccount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<FailureKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_recovery_at: Option<String>,
    pub candidates: Vec<CandidateEvaluation>,
}

fn reset_sort_key(ts: Option<Timestamp>) -> ResetSortKey {
    match ts {
        Some(t) => (0, t.as_nanosecond()),
        None => (1, i128::MAX),
    }
}

fn parse_ts(s: Option<&str>) -> Option<Timestamp> {
    s.and_then(|v| v.parse::<Timestamp>().ok())
}

fn format_pct(pct: f64) -> String {
    let rounded = (pct * 10.0).round() / 10.0;
    if (rounded - rounded.round()).abs() < 1e-6 {
        format!("{rounded:.0}%")
    } else {
        format!("{rounded:.1}%")
    }
}

pub fn evaluate(
    resolved: &ResolvedModel,
    inputs: &[CandidateInput],
    now: Timestamp,
) -> SelectionReport {
    let mut evals: Vec<CandidateEvaluation> = Vec::with_capacity(inputs.len());
    let mut eligible: Vec<EligibleRank> = Vec::new();
    let mut logged_in_count = 0usize;
    let mut valid_plan_count = 0usize;
    let mut quota_insufficient_count = 0usize;
    let mut earliest_recovery: Option<Timestamp> = None;

    let mut note_recovery = |ts: Option<Timestamp>| {
        if let Some(t) = ts
            && t > now
            && earliest_recovery.is_none_or(|cur| t < cur)
        {
            earliest_recovery = Some(t);
        }
    };

    for input in inputs {
        if input.logged_in {
            logged_in_count += 1;
        }
        let rec = input.usage.as_ref();
        let last_success_at = rec.and_then(|r| r.last_success_at.clone());
        let extracted = rec.and_then(|r| resolved.group.extract_buckets(&r.groups));
        let weekly_pct = extracted.and_then(|(w, _)| w.remaining_fraction).map(|v| v * 100.0);
        let five_h_pct = extracted.and_then(|(_, f)| f.remaining_fraction).map(|v| v * 100.0);
        let weekly_reset = extracted.and_then(|(w, _)| w.reset_time.clone());
        let five_h_reset = extracted.and_then(|(_, f)| f.reset_time.clone());
        let available_5h_pct = five_h_pct.map(|f| (f - input.reserved_5h_pct).max(0.0));

        let mut eval = CandidateEvaluation {
            account: input.account,
            alias: input.alias.clone(),
            logged_in: input.logged_in,
            plan: input.plan_name.clone(),
            min_weekly_pct: input.plan_policy.map(|p| p.min_weekly),
            task_5h_pct: input.plan_policy.map(|p| p.task_5h),
            weekly_remaining_pct: weekly_pct,
            weekly_reset_time: weekly_reset.clone(),
            five_h_remaining_pct: five_h_pct,
            five_h_reset_time: five_h_reset.clone(),
            reserved_5h_pct: input.reserved_5h_pct,
            available_5h_pct,
            running_instances: input.running_instances,
            last_success_at,
            eligible: false,
            selected: false,
            reason: String::new(),
        };

        if !input.logged_in {
            eval.reason = "not logged in".to_string();
            evals.push(eval);
            continue;
        }
        let Some(policy) = input.plan_policy else {
            eval.reason = match &input.plan_name {
                Some(name) => format!("unknown plan {name:?}"),
                None => "unreadable or empty plan".to_string(),
            };
            evals.push(eval);
            continue;
        };
        valid_plan_count += 1;

        let Some(rec) = rec else {
            eval.reason = "no usage data recorded".to_string();
            evals.push(eval);
            continue;
        };
        if !rec.ok {
            let err = rec.error.as_deref().unwrap_or("unknown error");
            eval.reason = format!("latest usage poll failed: {err}");
            evals.push(eval);
            continue;
        }
        let Some(last_success) = parse_ts(rec.last_success_at.as_deref()) else {
            eval.reason = "usage snapshot missing last_success_at".to_string();
            evals.push(eval);
            continue;
        };
        if is_older_than_ttl(last_success, now) {
            eval.reason = "usage snapshot expired (>20m old)".to_string();
            evals.push(eval);
            continue;
        }
        let Some((w_pct, f_pct)) = weekly_pct.zip(five_h_pct) else {
            eval.reason = format!(
                "incomplete quota data for {}",
                resolved.group.display_name()
            );
            evals.push(eval);
            continue;
        };
        let crossed_reset = [weekly_reset.as_deref(), five_h_reset.as_deref()]
            .into_iter()
            .flatten()
            .filter_map(|s| s.parse::<Timestamp>().ok())
            .any(|ts| ts <= now && last_success < ts);
        if crossed_reset {
            eval.reason = "usage snapshot predates window reset time".to_string();
            evals.push(eval);
            continue;
        }

        let weekly_ok = w_pct > 0.0 && (w_pct + PCT_EPS >= policy.min_weekly);
        let five_h_ok = (f_pct - input.reserved_5h_pct + PCT_EPS) >= policy.task_5h;
        if !weekly_ok || !five_h_ok {
            quota_insufficient_count += 1;
            let recovery = match (!weekly_ok, !five_h_ok) {
                (true, true) => parse_ts(weekly_reset.as_deref())
                    .zip(parse_ts(five_h_reset.as_deref()))
                    .map(|(w, f)| w.max(f)),
                (true, false) => parse_ts(weekly_reset.as_deref()),
                (false, true) => parse_ts(five_h_reset.as_deref()),
                (false, false) => None,
            };
            note_recovery(recovery);
            eval.reason = if !weekly_ok {
                if w_pct <= 0.0 {
                    "weekly quota exhausted (0%)".to_string()
                } else {
                    let remaining = format_pct(w_pct);
                    let minimum = format_pct(policy.min_weekly);
                    if remaining == minimum {
                        format!("weekly quota below minimum {}%", policy.min_weekly)
                    } else {
                        format!("weekly {remaining} below minimum {minimum}")
                    }
                }
            } else if input.reserved_5h_pct > 0.0 {
                let avail = (f_pct - input.reserved_5h_pct).max(0.0);
                format!(
                    "5h available {} ({} - {} reserved) below task_5h {}",
                    format_pct(avail),
                    format_pct(f_pct),
                    format_pct(input.reserved_5h_pct),
                    format_pct(policy.task_5h)
                )
            } else {
                format!(
                    "5h remaining {} below task_5h {}",
                    format_pct(f_pct),
                    format_pct(policy.task_5h)
                )
            };
            evals.push(eval);
            continue;
        }

        eval.eligible = true;
        eligible.push(EligibleRank {
            idx: evals.len(),
            weekly: reset_sort_key(parse_ts(weekly_reset.as_deref())),
            five_h: reset_sort_key(parse_ts(five_h_reset.as_deref())),
            instances: input.running_instances,
            account: input.account,
        });
        evals.push(eval);
    }

    eligible.sort_by_key(|r| (r.weekly, r.five_h, r.instances, r.account));

    if let Some(&winner) = eligible.first() {
        let tie_reason = if eligible.len() == 1 {
            "only eligible account".to_string()
        } else {
            let runner_up = eligible[1];
            if winner.weekly < runner_up.weekly {
                "earliest weekly reset".to_string()
            } else if winner.five_h < runner_up.five_h {
                "earliest 5h reset (tied on weekly reset)".to_string()
            } else if winner.instances < runner_up.instances {
                "fewest running instances (tied on reset times)".to_string()
            } else {
                format!(
                    "lowest account number agy-{} (tied on reset times and instances)",
                    winner.account
                )
            }
        };
        evals[winner.idx].selected = true;
        evals[winner.idx].reason = format!("selected: {tie_reason}");
        for other in eligible.iter().skip(1) {
            let reason = if winner.weekly < other.weekly {
                "eligible, later weekly reset"
            } else if winner.five_h < other.five_h {
                "eligible, later 5h reset"
            } else if winner.instances < other.instances {
                "eligible, more running instances"
            } else {
                "eligible, higher account number"
            };
            evals[other.idx].reason = reason.to_string();
        }
        let w = &evals[winner.idx];
        let selected = SelectedAccount {
            account: w.account,
            alias: w.alias.clone(),
            plan: w.plan.clone().unwrap_or_default(),
            weekly_remaining_pct: w.weekly_remaining_pct.unwrap_or(0.0),
            weekly_reset_time: w.weekly_reset_time.clone(),
            five_h_remaining_pct: w.five_h_remaining_pct.unwrap_or(0.0),
            five_h_reset_time: w.five_h_reset_time.clone(),
            reserved_5h_pct: w.reserved_5h_pct,
            available_5h_pct: w.available_5h_pct.unwrap_or(0.0),
            running_instances: w.running_instances,
            reason: tie_reason,
        };
        return SelectionReport {
            model: resolved.model.clone(),
            model_source: resolved.source.clone(),
            group: resolved.group,
            group_name: resolved.group.display_name().to_string(),
            evaluated_at: now.to_string(),
            selected: Some(selected),
            failure_kind: None,
            failure_reason: None,
            estimated_recovery_at: None,
            candidates: evals,
        };
    }

    let (failure_kind, failure_reason) = if logged_in_count == 0 {
        (
            FailureKind::NoLoggedInAccounts,
            "no logged-in accounts; run agy-<N> and sign in first".to_string(),
        )
    } else if valid_plan_count == 0 {
        (
            FailureKind::NoValidPlan,
            "no logged-in accounts have a valid plan configured; run `agy-accounts plan <N> <1x|5x|20x>`"
                .to_string(),
        )
    } else if quota_insufficient_count > 0 {
        (
            FailureKind::QuotaInsufficient,
            format!(
                "no eligible account for {} ({}): all configured accounts are below quota thresholds or unavailable",
                resolved.model,
                resolved.group.display_name()
            ),
        )
    } else {
        (
            FailureKind::DataUnavailable,
            format!(
                "no usable quota data for {} ({}): all configured accounts are missing valid usage data or failed their latest poll",
                resolved.model,
                resolved.group.display_name()
            ),
        )
    };

    SelectionReport {
        model: resolved.model.clone(),
        model_source: resolved.source.clone(),
        group: resolved.group,
        group_name: resolved.group.display_name().to_string(),
        evaluated_at: now.to_string(),
        selected: None,
        failure_kind: Some(failure_kind),
        failure_reason: Some(failure_reason),
        estimated_recovery_at: earliest_recovery.map(|t| t.to_string()),
        candidates: evals,
    }
}

/// Build candidate inputs from disk (logged-in accounts, plans, aliases, usage)
/// combined with live daemon reservation/instance state.
pub fn collect_candidates(
    paths: &Paths,
    cfg: &PlanConfig,
    group: ModelGroup,
    reservations: &ReservationBook,
    instance_counts: &HashMap<u32, usize>,
) -> Vec<CandidateInput> {
    let logged_in = usage::accounts(paths);
    let aliases = alias::load_all(paths);
    let plans = crate::plan::load_all(paths);
    let mut all_accounts = logged_in.clone();
    for &acc in plans.keys() {
        if !all_accounts.contains(&acc) {
            all_accounts.push(acc);
        }
    }
    all_accounts.sort_unstable();
    all_accounts
        .into_iter()
        .map(|account| {
            let is_logged = logged_in.contains(&account);
            let plan_name = plans.get(&account).cloned();
            let plan_policy = plan_name.as_deref().and_then(|p| cfg.get(p));
            let usage = if is_logged {
                usage::load(paths, account)
            } else {
                None
            };
            CandidateInput {
                account,
                alias: aliases.get(&account).cloned(),
                logged_in: is_logged,
                plan_name,
                plan_policy,
                usage,
                reserved_5h_pct: reservations.reserved_pct(account, group),
                running_instances: instance_counts.get(&account).copied().unwrap_or(0),
            }
        })
        .collect()
}

/// Determine which logged-in, validly-planned accounts need an on-demand refresh.
pub fn stale_accounts(
    paths: &Paths,
    cfg: &PlanConfig,
    group: ModelGroup,
    now: Timestamp,
) -> Vec<u32> {
    let logged_in = usage::accounts(paths);
    let plans = crate::plan::load_all(paths);
    logged_in
        .into_iter()
        .filter(|acc| plans.get(acc).and_then(|p| cfg.get(p)).is_some())
        .filter(|acc| {
            let rec = usage::load(paths, *acc);
            needs_refresh(rec.as_ref(), group, now)
        })
        .collect()
}

/// One-line interactive launch summary printed to stderr by `agyc`.
pub fn format_launch_line(report: &SelectionReport) -> Option<String> {
    let sel = report.selected.as_ref()?;
    let name = alias::display(sel.account, sel.alias.as_deref());
    let w_reset = sel
        .weekly_reset_time
        .as_deref()
        .map(usage::until)
        .filter(|s| !s.is_empty());
    let f_reset = sel
        .five_h_reset_time
        .as_deref()
        .map(usage::until)
        .filter(|s| !s.is_empty());
    let w_part = match w_reset {
        Some(r) => format!(
            "weekly {} (resets {r})",
            format_pct(sel.weekly_remaining_pct)
        ),
        None => format!("weekly {}", format_pct(sel.weekly_remaining_pct)),
    };
    let f_base = if sel.reserved_5h_pct > 0.0 {
        format!(
            "5h {} (avail {})",
            format_pct(sel.five_h_remaining_pct),
            format_pct(sel.available_5h_pct)
        )
    } else {
        format!("5h {}", format_pct(sel.five_h_remaining_pct))
    };
    let f_part = match f_reset {
        Some(r) => format!("{f_base} (resets {r})"),
        None => f_base,
    };
    Some(format!(
        "agyc: {name} [{}] {}: {w_part}, {f_part}",
        sel.plan, report.group_name
    ))
}

/// Concise multi-line error description when no candidate is eligible.
pub fn format_failure(report: &SelectionReport) -> String {
    let mut out = report
        .failure_reason
        .clone()
        .unwrap_or_else(|| "no eligible account found".to_string());
    if let Some(rec) = report.estimated_recovery_at.as_deref() {
        let hint = usage::until(rec);
        if !hint.is_empty() {
            out.push_str(&format!("\nestimated earliest recovery: {hint}"));
        }
    }
    for c in &report.candidates {
        let name = alias::display(c.account, c.alias.as_deref());
        let plan = c.plan.as_deref().unwrap_or("-");
        out.push_str(&format!("\n  {name} [{plan}]: {}", c.reason));
    }
    out
}

/// Human-readable preview table for `agy-accounts select`.
pub fn render_preview(report: &SelectionReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "model: {} (from {}) -> {}\n",
        report.model, report.model_source, report.group_name
    ));
    if let Some(sel) = &report.selected {
        let name = alias::display(sel.account, sel.alias.as_deref());
        out.push_str(&format!(
            "selected: {name} [{}] ({})\n",
            sel.plan, sel.reason
        ));
    } else {
        out.push_str(&format!(
            "selected: none ({})\n",
            report
                .failure_reason
                .as_deref()
                .unwrap_or("no eligible account")
        ));
        if let Some(rec) = report.estimated_recovery_at.as_deref() {
            let hint = usage::until(rec);
            if !hint.is_empty() {
                out.push_str(&format!("estimated recovery: {hint}\n"));
            }
        }
    }
    if report.candidates.is_empty() {
        return out;
    }
    let mut rows: Vec<[String; 8]> = vec![[
        "ACCOUNT".into(),
        "PLAN".into(),
        "WEEKLY".into(),
        "5H".into(),
        "RESERVED".into(),
        "AVAIL".into(),
        "INST".into(),
        "RESULT".into(),
    ]];
    for c in &report.candidates {
        let name = alias::display(c.account, c.alias.as_deref());
        let plan = c.plan.clone().unwrap_or_else(|| "-".into());
        let weekly = match c.weekly_remaining_pct {
            Some(p) => match c
                .weekly_reset_time
                .as_deref()
                .map(usage::until)
                .filter(|s| !s.is_empty())
            {
                Some(r) => format!("{} ({r})", format_pct(p)),
                None => format_pct(p),
            },
            None => "-".into(),
        };
        let five_h = match c.five_h_remaining_pct {
            Some(p) => match c
                .five_h_reset_time
                .as_deref()
                .map(usage::until)
                .filter(|s| !s.is_empty())
            {
                Some(r) => format!("{} ({r})", format_pct(p)),
                None => format_pct(p),
            },
            None => "-".into(),
        };
        let reserved = format_pct(c.reserved_5h_pct);
        let avail = c
            .available_5h_pct
            .map(format_pct)
            .unwrap_or_else(|| "-".into());
        let inst = c.running_instances.to_string();
        rows.push([
            name,
            plan,
            weekly,
            five_h,
            reserved,
            avail,
            inst,
            c.reason.clone(),
        ]);
    }
    let widths: Vec<usize> = (0..8)
        .map(|col| rows.iter().map(|r| r[col].chars().count()).max().unwrap_or(0))
        .collect();
    for r in &rows {
        let line: Vec<String> = r
            .iter()
            .enumerate()
            .map(|(col, val)| {
                if matches!(col, 4..=6) {
                    format!("{val:>w$}", w = widths[col])
                } else {
                    format!("{val:<w$}", w = widths[col])
                }
            })
            .collect();
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
    }
    out
}

#[cfg(test)]
#[path = "select_tests.rs"]
mod tests;
