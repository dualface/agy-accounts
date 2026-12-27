//! Account subscription plans (`~/.agy-accounts/<N>/plan`) and threshold
//! configuration (`~/.agy-accounts/config.json`).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::paths::Paths;

pub const DEFAULT: &str = "1x";
const DEFAULT_MIN_WEEKLY: f64 = 5.0;
const FILE: &str = "plan";
const MAX_CHARS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PlanPolicy {
    pub min_weekly: f64,
    pub task_5h: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanConfig {
    pub plans: BTreeMap<String, PlanPolicy>,
}

impl PlanConfig {
    pub fn defaults() -> Self {
        let mut plans = BTreeMap::new();
        plans.insert(
            "20x".to_string(),
            PlanPolicy {
                min_weekly: DEFAULT_MIN_WEEKLY,
                task_5h: 10.0,
            },
        );
        plans.insert(
            "5x".to_string(),
            PlanPolicy {
                min_weekly: DEFAULT_MIN_WEEKLY,
                task_5h: 40.0,
            },
        );
        plans.insert(
            DEFAULT.to_string(),
            PlanPolicy {
                min_weekly: DEFAULT_MIN_WEEKLY,
                task_5h: 100.0,
            },
        );
        Self { plans }
    }

    pub fn get(&self, name: &str) -> Option<PlanPolicy> {
        self.plans.get(name).copied()
    }

    pub fn names(&self) -> Vec<&str> {
        self.plans.keys().map(String::as_str).collect()
    }
}

#[derive(Debug, Deserialize)]
struct RawConfig {
    #[serde(default)]
    plans: BTreeMap<String, RawPlanPolicy>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPlanPolicy {
    min_weekly: Option<f64>,
    task_5h: Option<f64>,
}

pub fn validate_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() {
        bail!("plan name must not be empty");
    }
    if name.chars().count() > MAX_CHARS {
        bail!("plan name must be at most {MAX_CHARS} characters");
    }
    if name.chars().any(char::is_control) {
        bail!("plan name must not contain control characters");
    }
    Ok(name.to_string())
}

fn validate_policy(name: &str, policy: PlanPolicy) -> Result<PlanPolicy> {
    if !policy.min_weekly.is_finite() || !(0.0..=100.0).contains(&policy.min_weekly) {
        bail!(
            "invalid plan {name:?}: min_weekly must be between 0 and 100 (got {})",
            policy.min_weekly
        );
    }
    if !policy.task_5h.is_finite() || policy.task_5h <= 0.0 || policy.task_5h > 100.0 {
        bail!(
            "invalid plan {name:?}: task_5h must be greater than 0 and at most 100 (got {})",
            policy.task_5h
        );
    }
    Ok(policy)
}

pub fn parse_config(text: &str) -> Result<PlanConfig> {
    let raw: RawConfig = serde_json::from_str(text).context("parse config JSON")?;
    let mut cfg = PlanConfig::defaults();
    for (name, override_policy) in raw.plans {
        if name.trim() != name {
            bail!("invalid plan name {name:?}: leading or trailing whitespace is not allowed");
        }
        validate_name(&name)?;
        let base = cfg.plans.get(&name).copied();
        let min_weekly = match override_policy.min_weekly {
            Some(v) => v,
            None => base.map_or(DEFAULT_MIN_WEEKLY, |b| b.min_weekly),
        };
        let task_5h = match override_policy.task_5h {
            Some(v) => v,
            None => match base {
                Some(b) => b.task_5h,
                None => bail!("invalid plan {name:?}: missing required field task_5h"),
            },
        };
        let policy = validate_policy(
            &name,
            PlanPolicy {
                min_weekly,
                task_5h,
            },
        )?;
        cfg.plans.insert(name, policy);
    }
    Ok(cfg)
}

/// Load `~/.agy-accounts/config.json`, falling back to built-in defaults only
/// when the file does not exist.
pub fn load_config(paths: &Paths) -> Result<PlanConfig> {
    let path = paths.config();
    let text = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(PlanConfig::defaults()),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    parse_config(&text).with_context(|| format!("load {}", path.display()))
}

pub fn load(paths: &Paths, account: u32) -> Option<String> {
    let s = match fs::read_to_string(paths.account(account).dir.join(FILE)) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(DEFAULT.into()),
        Err(_) => return None,
    };
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// Effective plans for existing account directories, including implicit 1x.
pub fn load_all(paths: &Paths) -> HashMap<u32, String> {
    fs::read_dir(&paths.root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|n| *n > 0)
        .filter_map(|n| Some((n, load(paths, n)?)))
        .collect()
}

pub fn set(paths: &Paths, account: u32, raw: &str) -> Result<String> {
    let name = validate_name(raw)?;
    let cfg = load_config(paths)?;
    if !cfg.plans.contains_key(&name) {
        bail!(
            "unknown plan {name:?}; configured plans: {}",
            cfg.names().join(", ")
        );
    }
    let dir = paths.account(account).dir;
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    crate::shared::write_atomic(&dir.join(FILE), format!("{name}\n").as_bytes())
        .with_context(|| format!("write {}", dir.join(FILE).display()))?;
    Ok(name)
}

/// Returns whether a plan existed.
pub fn clear(paths: &Paths, account: u32) -> Result<bool> {
    match fs::remove_file(paths.account(account).dir.join(FILE)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths(tag: &str) -> Paths {
        let home = std::env::temp_dir().join(format!("agy-plan-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let root = home.join(".agy-accounts");
        Paths {
            real_gemini: home.join(".gemini"),
            real: home.join(".gemini/antigravity-cli"),
            #[cfg(target_os = "linux")]
            real_cfg: home.join(".config/antigravity"),
            runtime: root.join("run"),
            root,
            home,
        }
    }

    #[test]
    fn defaults_and_overrides() {
        let p = temp_paths("cfg");
        let cfg = load_config(&p).unwrap();
        assert_eq!(
            cfg.get(DEFAULT),
            Some(PlanPolicy {
                min_weekly: 5.0,
                task_5h: 100.0
            })
        );
        assert_eq!(
            cfg.get("20x"),
            Some(PlanPolicy {
                min_weekly: 5.0,
                task_5h: 10.0
            })
        );
        assert_eq!(
            cfg.get("5x"),
            Some(PlanPolicy {
                min_weekly: 5.0,
                task_5h: 40.0
            })
        );

        fs::create_dir_all(&p.root).unwrap();
        fs::write(
            p.config(),
            r#"{"plans":{
                "20x":{"min_weekly":0,"task_5h":12.5},
                "pro":{"min_weekly":10,"task_5h":25},
                "custom":{"task_5h":20}
            }}"#,
        )
        .unwrap();
        let cfg = load_config(&p).unwrap();
        assert_eq!(
            cfg.get("20x"),
            Some(PlanPolicy {
                min_weekly: 0.0,
                task_5h: 12.5
            })
        );
        assert_eq!(
            cfg.get("5x"),
            Some(PlanPolicy {
                min_weekly: 5.0,
                task_5h: 40.0
            })
        );
        assert_eq!(
            cfg.get("pro"),
            Some(PlanPolicy {
                min_weekly: 10.0,
                task_5h: 25.0
            })
        );
        assert_eq!(cfg.get("custom").unwrap().min_weekly, 5.0);
        fs::remove_dir_all(&p.home).unwrap();
    }

    #[test]
    fn rejects_invalid_configs() {
        assert!(parse_config("not json").is_err());
        assert!(parse_config(r#"{"plans":{"20x":{"min_weekly":-1,"task_5h":10}}}"#).is_err());
        assert!(parse_config(r#"{"plans":{"20x":{"min_weekly":101,"task_5h":10}}}"#).is_err());
        assert!(parse_config(r#"{"plans":{"20x":{"min_weekly":0,"task_5h":0}}}"#).is_err());
        assert!(parse_config(r#"{"plans":{"20x":{"min_weekly":0,"task_5h":-5}}}"#).is_err());
        assert!(parse_config(r#"{"plans":{"20x":{"min_weekly":0,"task_5h":100.1}}}"#).is_err());
        assert!(parse_config(r#"{"plans":{"custom":{"min_weekly":10}}}"#).is_err());
        assert!(parse_config(r#"{"plans":{"20x":{"unknown":1}}}"#).is_err());
        assert!(parse_config(r#"{"plans":{" 20x":{"min_weekly":0,"task_5h":10}}}"#).is_err());
    }

    #[test]
    fn set_load_clear_and_reject_unknown() {
        let p = temp_paths("set");
        assert_eq!(load(&p, 1).as_deref(), Some("1x"));
        assert_eq!(set(&p, 1, "1x").unwrap(), "1x");
        assert!(set(&p, 1, "unknown").is_err());
        assert_eq!(set(&p, 1, " 20x ").unwrap(), "20x");
        assert_eq!(load(&p, 1).as_deref(), Some("20x"));
        assert_eq!(set(&p, 2, "5x").unwrap(), "5x");
        assert_eq!(load_all(&p).len(), 2);
        assert!(clear(&p, 1).unwrap());
        assert!(!clear(&p, 1).unwrap());
        assert_eq!(load(&p, 1).as_deref(), Some("1x"));
        fs::remove_dir_all(&p.home).unwrap();
    }
}
