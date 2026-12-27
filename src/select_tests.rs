use super::*;
use crate::usage::{Bucket, Group};

fn ts(s: &str) -> Timestamp {
    s.parse::<Timestamp>().unwrap()
}

fn gemini_record(
    account: u32,
    polled_at: &str,
    ok: bool,
    w: (f64, Option<&str>),
    f: (f64, Option<&str>),
) -> Record {
    Record {
        account,
        polled_at: polled_at.into(),
        ok,
        error: (!ok).then(|| "poll failed".into()),
        last_success_at: Some(polled_at.into()),
        groups: vec![Group {
            name: "Gemini Models".into(),
            buckets: vec![
                Bucket {
                    id: "gemini-weekly".into(),
                    name: "Weekly".into(),
                    window: "weekly".into(),
                    remaining_fraction: Some(w.0),
                    reset_time: w.1.map(str::to_string),
                },
                Bucket {
                    id: "gemini-5h".into(),
                    name: "5h".into(),
                    window: "5h".into(),
                    remaining_fraction: Some(f.0),
                    reset_time: f.1.map(str::to_string),
                },
            ],
        }],
    }
}

fn resolved_gemini() -> ResolvedModel {
    ResolvedModel {
        model: "gemini-4-neon-high".into(),
        source: "--model".into(),
        group: ModelGroup::Gemini,
    }
}

#[test]
fn threshold_boundaries_and_rounding_vs_raw_fraction() {
    let now = ts("2026-12-19T10:00:00Z");
    let p20 = PlanPolicy {
        min_weekly: 0.0,
        task_5h: 10.0,
    };
    let p_min14 = PlanPolicy {
        min_weekly: 14.0,
        task_5h: 10.0,
    };
    let mk = |account, policy, w, f, reserved| CandidateInput {
        account,
        alias: None,
        logged_in: true,
        plan_name: Some("20x".into()),
        plan_policy: Some(policy),
        usage: Some(gemini_record(
            account,
            "2026-12-19T09:55:00Z",
            true,
            (w, Some("2026-12-20T00:00:00Z")),
            (f, Some("2026-12-19T12:00:00Z")),
        )),
        reserved_5h_pct: reserved,
        running_instances: 0,
    };

    let inputs = vec![
        mk(1, p20, 0.0, 0.8, 0.0), // weekly == 0 rejected even with min_weekly == 0
        mk(2, p20, 0.5, 0.099, 0.0), // 9.9% displays as 10% -> still rejected
        mk(3, p_min14, 0.1399, 0.8, 0.0), // 13.99% displays as 14% -> rejected
        mk(4, p20, 0.004, 0.30, 20.0), // 0.4% > 0 and 30% - 20% == 10% -> eligible
    ];
    let report = evaluate(&resolved_gemini(), &inputs, now);
    assert_eq!(report.selected.as_ref().map(|s| s.account), Some(4));
    assert!(!report.candidates[0].eligible);
    assert!(!report.candidates[1].eligible);
    assert!(!report.candidates[2].eligible);
    assert!(report.candidates[3].eligible);

    let defaults = PlanConfig::defaults();
    for (name, min) in [("1x", 20), ("5x", 10), ("20x", 5)] {
        let candidate = |account, weekly| CandidateInput {
            plan_name: Some(name.into()),
            ..mk(account, defaults.get(name).unwrap(), weekly, 1.0, 0.0)
        };
        let cutoff = f64::from(min) / 100.0;
        // The first account rounds up to the cutoff but must still be excluded.
        let inputs = [candidate(1, cutoff - 0.0001), candidate(2, cutoff)];
        let report = evaluate(&resolved_gemini(), &inputs, now);
        assert!(!report.candidates[0].eligible, "{name}");
        assert_eq!(
            report.candidates[0].reason,
            format!("weekly quota below minimum {min}%")
        );
        assert!(report.candidates[1].eligible, "{name}");
        assert_eq!(report.selected.unwrap().account, 2, "{name}");
    }
}

#[test]
fn tie_breaking_and_missing_reset_ordering() {
    let now = ts("2026-12-19T10:00:00Z");
    let p20 = PlanPolicy {
        min_weekly: 0.0,
        task_5h: 10.0,
    };
    let mk = |acc: u32, w_r: Option<&str>, f_r: Option<&str>, inst: usize| CandidateInput {
        account: acc,
        alias: None,
        logged_in: true,
        plan_name: Some("20x".into()),
        plan_policy: Some(p20),
        usage: Some(gemini_record(
            acc,
            "2026-12-19T09:55:00Z",
            true,
            (0.5, w_r),
            (0.8, f_r),
        )),
        reserved_5h_pct: 0.0,
        running_instances: inst,
    };

    let r = evaluate(
        &resolved_gemini(),
        &[
            mk(
                1,
                Some("2026-12-21T00:00:00Z"),
                Some("2026-12-19T11:00:00Z"),
                0,
            ),
            mk(
                2,
                Some("2026-12-20T00:00:00Z"),
                Some("2026-12-19T14:00:00Z"),
                5,
            ),
            mk(3, None, Some("2026-12-19T10:30:00Z"), 0),
        ],
        now,
    );
    assert_eq!(r.selected.unwrap().account, 2);

    let r = evaluate(
        &resolved_gemini(),
        &[
            mk(1, None, Some("2026-12-19T11:00:00Z"), 0),
            mk(2, Some("2026-12-25T00:00:00Z"), None, 3),
        ],
        now,
    );
    assert_eq!(r.selected.unwrap().account, 2);

    let r = evaluate(
        &resolved_gemini(),
        &[
            mk(1, Some("2026-12-20T00:00:00Z"), None, 0),
            mk(
                2,
                Some("2026-12-20T00:00:00Z"),
                Some("2026-12-19T12:00:00Z"),
                2,
            ),
            mk(
                3,
                Some("2026-12-20T00:00:00Z"),
                Some("2026-12-19T11:00:00Z"),
                4,
            ),
        ],
        now,
    );
    assert_eq!(r.selected.unwrap().account, 3);

    let r = evaluate(
        &resolved_gemini(),
        &[
            mk(
                5,
                Some("2026-12-20T00:00:00Z"),
                Some("2026-12-19T11:00:00Z"),
                2,
            ),
            mk(
                4,
                Some("2026-12-20T00:00:00Z"),
                Some("2026-12-19T11:00:00Z"),
                1,
            ),
            mk(
                2,
                Some("2026-12-20T00:00:00Z"),
                Some("2026-12-19T11:00:00Z"),
                1,
            ),
        ],
        now,
    );
    assert_eq!(r.selected.unwrap().account, 2);
}

#[test]
fn cache_freshness_and_reset_crossing() {
    let now = ts("2026-12-19T10:20:00Z");
    assert!(needs_refresh(None, ModelGroup::Gemini, now));

    let fresh = gemini_record(
        1,
        "2026-12-19T10:00:00Z",
        true,
        (0.5, Some("2026-12-20T00:00:00Z")),
        (0.8, Some("2026-12-19T11:00:00Z")),
    );
    assert!(!needs_refresh(Some(&fresh), ModelGroup::Gemini, now));

    let stale = gemini_record(
        1,
        "2026-12-19T09:59:59Z",
        true,
        (0.5, Some("2026-12-20T00:00:00Z")),
        (0.8, Some("2026-12-19T11:00:00Z")),
    );
    assert!(needs_refresh(Some(&stale), ModelGroup::Gemini, now));

    let crossed = gemini_record(
        1,
        "2026-12-19T10:15:00Z",
        true,
        (0.5, Some("2026-12-20T00:00:00Z")),
        (0.1, Some("2026-12-19T10:20:00Z")),
    );
    assert!(needs_refresh(Some(&crossed), ModelGroup::Gemini, now));

    // Missing target group buckets trigger refresh even within 20m TTL.
    assert!(needs_refresh(Some(&fresh), ModelGroup::ThirdParty, now));

    let recent_fail = gemini_record(
        1,
        "2026-12-19T10:15:00Z",
        false,
        (0.5, Some("2026-12-20T00:00:00Z")),
        (0.8, Some("2026-12-19T11:00:00Z")),
    );
    assert!(!needs_refresh(Some(&recent_fail), ModelGroup::Gemini, now));
}

#[test]
fn no_candidate_recovery_estimate_and_classification() {
    let now = ts("2026-12-19T10:00:00Z");
    let p20 = PlanPolicy {
        min_weekly: 0.0,
        task_5h: 10.0,
    };
    let inputs = vec![
        CandidateInput {
            account: 1,
            alias: Some("work".into()),
            logged_in: true,
            plan_name: Some("20x".into()),
            plan_policy: Some(p20),
            usage: Some(gemini_record(
                1,
                "2026-12-19T09:55:00Z",
                true,
                (0.0, Some("2026-12-21T00:00:00Z")),
                (0.9, Some("2026-12-19T10:30:00Z")),
            )),
            reserved_5h_pct: 0.0,
            running_instances: 0,
        },
        CandidateInput {
            account: 2,
            alias: Some("home".into()),
            logged_in: true,
            plan_name: Some("20x".into()),
            plan_policy: Some(p20),
            usage: Some(gemini_record(
                2,
                "2026-12-19T09:55:00Z",
                true,
                (0.5, Some("2026-12-22T00:00:00Z")),
                (0.05, Some("2026-12-19T11:15:00Z")),
            )),
            reserved_5h_pct: 0.0,
            running_instances: 0,
        },
    ];
    let report = evaluate(&resolved_gemini(), &inputs, now);
    assert!(report.selected.is_none());
    assert_eq!(report.failure_kind, Some(FailureKind::QuotaInsufficient));
    assert_eq!(
        report.estimated_recovery_at.as_deref(),
        Some("2026-12-19T11:15:00Z")
    );

    // When both weekly and 5h fail on one account, recovery uses the later reset.
    let both_low = vec![CandidateInput {
        account: 1,
        alias: None,
        logged_in: true,
        plan_name: Some("20x".into()),
        plan_policy: Some(p20),
        usage: Some(gemini_record(
            1,
            "2026-12-19T09:55:00Z",
            true,
            (0.0, Some("2026-12-19T12:00:00Z")),
            (0.05, Some("2026-12-19T14:00:00Z")),
        )),
        reserved_5h_pct: 0.0,
        running_instances: 0,
    }];
    let r2 = evaluate(&resolved_gemini(), &both_low, now);
    assert_eq!(
        r2.estimated_recovery_at.as_deref(),
        Some("2026-12-19T14:00:00Z")
    );
}
