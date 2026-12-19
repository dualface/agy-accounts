//! Human-readable account aliases, stored in `~/.agy-accounts/<N>/alias`.

use std::collections::HashMap;
use std::fs;

use anyhow::{Context, Result, bail};

use crate::paths::Paths;

const FILE: &str = "alias";
const MAX_CHARS: usize = 32;

/// Validate and normalize an alias; rejects instead of silently rewriting.
pub fn validate(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() {
        bail!("alias must not be empty");
    }
    if name.chars().count() > MAX_CHARS {
        bail!("alias must be at most {MAX_CHARS} characters");
    }
    if name.chars().any(char::is_control) {
        bail!("alias must not contain control characters");
    }
    Ok(name.to_string())
}

pub fn load(paths: &Paths, account: u32) -> Option<String> {
    let s = fs::read_to_string(paths.account(account).dir.join(FILE)).ok()?;
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// Aliases of every account that has one.
pub fn load_all(paths: &Paths) -> HashMap<u32, String> {
    fs::read_dir(&paths.root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|n| Some((n, load(paths, n)?)))
        .collect()
}

pub fn set(paths: &Paths, account: u32, raw: &str) -> Result<String> {
    let name = validate(raw)?;
    if let Some((other, _)) = load_all(paths)
        .into_iter()
        .find(|(n, a)| *n != account && *a == name)
    {
        bail!("alias {name:?} is already used by account {other}");
    }
    let dir = paths.account(account).dir;
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let tmp = dir.join(format!("{FILE}.tmp"));
    fs::write(&tmp, format!("{name}\n"))?;
    fs::rename(&tmp, dir.join(FILE))?;
    Ok(name)
}

/// Returns whether an alias existed.
pub fn clear(paths: &Paths, account: u32) -> Result<bool> {
    match fs::remove_file(paths.account(account).dir.join(FILE)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// `alias (agy-N)` when an alias is set, otherwise `agy-N`.
pub fn display(account: u32, alias: Option<&str>) -> String {
    match alias {
        Some(a) => format!("{a} (agy-{account})"),
        None => format!("agy-{account}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths(tag: &str) -> Paths {
        let home = std::env::temp_dir().join(format!("agy-alias-{tag}-{}", std::process::id()));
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
    fn validates_input() {
        assert_eq!(validate("  work  ").unwrap(), "work");
        assert!(validate("   ").is_err());
        assert!(validate("a\nb").is_err());
        assert!(validate(&"x".repeat(33)).is_err());
    }

    #[test]
    fn set_load_clear_and_reject_duplicates() {
        let p = temp_paths("set");
        assert_eq!(load(&p, 1), None);
        assert_eq!(set(&p, 1, "work").unwrap(), "work");
        assert_eq!(load(&p, 1).as_deref(), Some("work"));
        assert!(set(&p, 2, "work").is_err());
        assert!(set(&p, 1, "work").is_ok());
        assert_eq!(load_all(&p).len(), 1);
        assert!(clear(&p, 1).unwrap());
        assert!(!clear(&p, 1).unwrap());
        assert_eq!(load(&p, 1), None);
        fs::remove_dir_all(&p.home).unwrap();
    }

    #[test]
    fn display_includes_command_name() {
        assert_eq!(display(2, Some("home")), "home (agy-2)");
        assert_eq!(display(2, None), "agy-2");
    }
}
