//! Target model resolution (`--model` -> `--settings` -> shared `settings.json`),
//! model-to-quota-group classification, and interactive launch detection.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::paths::Paths;
use crate::usage::{Bucket, Group};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModelGroup {
    #[serde(rename = "gemini")]
    Gemini,
    #[serde(rename = "3p")]
    ThirdParty,
}

impl ModelGroup {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Gemini => "Gemini Models",
            Self::ThirdParty => "Claude and GPT models",
        }
    }

    pub fn weekly_bucket_id(self) -> &'static str {
        match self {
            Self::Gemini => "gemini-weekly",
            Self::ThirdParty => "3p-weekly",
        }
    }

    pub fn five_h_bucket_id(self) -> &'static str {
        match self {
            Self::Gemini => "gemini-5h",
            Self::ThirdParty => "3p-5h",
        }
    }

    pub fn extract_buckets(self, groups: &[Group]) -> Option<(&Bucket, &Bucket)> {
        let mut weekly = None;
        let mut five_h = None;
        for g in groups {
            for b in &g.buckets {
                if b.id == self.weekly_bucket_id() {
                    weekly = Some(b);
                } else if b.id == self.five_h_bucket_id() {
                    five_h = Some(b);
                }
            }
        }
        let (w, f) = (weekly?, five_h?);
        if !valid_fraction(w.remaining_fraction) || !valid_fraction(f.remaining_fraction) {
            return None;
        }
        Some((w, f))
    }

    pub fn has_valid_five_h(self, groups: &[Group]) -> bool {
        groups
            .iter()
            .flat_map(|g| &g.buckets)
            .any(|b| b.id == self.five_h_bucket_id() && valid_fraction(b.remaining_fraction))
    }

    pub fn covered_groups(groups: &[Group]) -> Vec<ModelGroup> {
        [ModelGroup::Gemini, ModelGroup::ThirdParty]
            .into_iter()
            .filter(|g| g.has_valid_five_h(groups))
            .collect()
    }
}

pub fn valid_fraction(v: Option<f64>) -> bool {
    v.is_some_and(|x| x.is_finite() && (0.0..=1.0).contains(&x))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedModel {
    pub model: String,
    pub source: String,
    pub group: ModelGroup,
}

pub fn classify_model(raw: &str) -> Result<ModelGroup> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("model name is empty; specify a Gemini, Claude, or GPT model");
    }
    let lower = trimmed.to_ascii_lowercase();
    let mut is_gemini = false;
    let mut is_3p = false;
    for tok in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if tok.is_empty() {
            continue;
        }
        if tok == "gemini" || tok.starts_with("gemini") || tok == "orchestrator" {
            is_gemini = true;
        }
        if tok == "claude"
            || tok.starts_with("claude")
            || tok == "gpt"
            || tok.starts_with("gpt")
            || tok == "chatgpt"
            || tok == "openai"
            || matches!(tok, "opus" | "sonnet" | "haiku" | "o1" | "o3" | "o4")
        {
            is_3p = true;
        }
    }
    match (is_gemini, is_3p) {
        (true, false) => Ok(ModelGroup::Gemini),
        (false, true) => Ok(ModelGroup::ThirdParty),
        (true, true) => bail!(
            "model {trimmed:?} matches both Gemini and Claude/GPT quota groups; pass an explicit --model"
        ),
        (false, false) => bail!(
            "cannot map model {trimmed:?} to Gemini or Claude/GPT quota group; specify a Gemini, Claude, or GPT model via --model, --settings, or ~/.gemini/antigravity-cli/settings.json"
        ),
    }
}

fn is_value_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--add-dir"
            | "-add-dir"
            | "--agent"
            | "-agent"
            | "--conversation"
            | "-conversation"
            | "-r"
            | "--resume"
            | "-resume"
            | "--effort"
            | "-effort"
            | "--hub-port"
            | "-hub-port"
            | "-i"
            | "--prompt-interactive"
            | "-prompt-interactive"
            | "--input-format"
            | "-input-format"
            | "--json-schema"
            | "-json-schema"
            | "--log-file"
            | "-log-file"
            | "--mode"
            | "-mode"
            | "--model"
            | "-model"
            | "--output-format"
            | "-output-format"
            | "-p"
            | "--print"
            | "-print"
            | "--prompt"
            | "-prompt"
            | "--print-timeout"
            | "-print-timeout"
            | "--project"
            | "-project"
            | "--settings"
            | "-settings"
    )
}

fn is_non_interactive_flag(flag: &str) -> bool {
    matches!(
        flag,
        "-p" | "--print"
            | "-print"
            | "--prompt"
            | "-prompt"
            | "--output-format"
            | "-output-format"
            | "--input-format"
            | "-input-format"
            | "--json-schema"
            | "-json-schema"
            | "--hub"
            | "-hub"
            | "-h"
            | "--help"
            | "-help"
            | "-v"
            | "--version"
            | "-version"
    )
}

fn is_non_interactive_subcommand(arg: &str) -> bool {
    matches!(
        arg,
        "acp"
            | "agent"
            | "agents"
            | "changelog"
            | "conversations"
            | "help"
            | "install"
            | "login"
            | "logout"
            | "mcp"
            | "mic-serve"
            | "models"
            | "plugin"
            | "plugins"
            | "remote-control"
            | "server"
            | "update"
            | "usage"
    )
}

fn split_flag_eq(arg: &OsStr) -> Option<(&str, OsString)> {
    let bytes = arg.as_encoded_bytes();
    let eq = bytes.iter().position(|b| *b == b'=')?;
    let flag = std::str::from_utf8(&bytes[..eq]).ok()?;
    // SAFETY: `b'='` is an ASCII byte, so splitting after it preserves valid
    // platform-encoded (UTF-8 / WTF-8) OsStr boundaries.
    let val = unsafe { OsString::from_encoded_bytes_unchecked(bytes[eq + 1..].to_vec()) };
    Some((flag, val))
}

#[derive(Default)]
struct ScannedArgs {
    model: Option<Result<String>>,
    settings: Vec<OsString>,
    non_interactive: bool,
}

fn scan_agy_args(args: &[OsString]) -> Result<ScannedArgs> {
    let mut out = ScannedArgs::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            break;
        }
        let bytes = arg.as_encoded_bytes();
        if !bytes.starts_with(b"-") || bytes == b"-" {
            if let Some(s) = arg.to_str()
                && is_non_interactive_subcommand(s)
            {
                out.non_interactive = true;
            }
            break;
        }
        if let Some((flag, val)) = split_flag_eq(arg) {
            if is_non_interactive_flag(flag) {
                out.non_interactive = true;
            }
            if matches!(flag, "--model" | "-model") {
                let s = val
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("--model value must be valid UTF-8"))?;
                if s.trim().is_empty() {
                    out.model = Some(Err(anyhow::anyhow!("--model value must not be empty")));
                } else {
                    out.model = Some(Ok(s));
                }
            } else if matches!(flag, "--settings" | "-settings") {
                out.settings.push(val);
            }
            i += 1;
            continue;
        }
        let Some(flag) = arg.to_str() else {
            i += 1;
            continue;
        };
        if is_non_interactive_flag(flag) {
            out.non_interactive = true;
        }
        if matches!(flag, "--model" | "-model") {
            let Some(val) = args.get(i + 1) else {
                bail!("--model requires a value");
            };
            let s = val
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("--model value must be valid UTF-8"))?;
            if s.trim().is_empty() {
                out.model = Some(Err(anyhow::anyhow!("--model value must not be empty")));
            } else {
                out.model = Some(Ok(s.to_string()));
            }
            i += 2;
            continue;
        }
        if matches!(flag, "--settings" | "-settings") {
            let Some(val) = args.get(i + 1) else {
                bail!("--settings requires a value");
            };
            out.settings.push(val.clone());
            i += 2;
            continue;
        }
        if is_value_flag(flag) {
            i += 2;
        } else {
            i += 1;
        }
    }
    Ok(out)
}

pub fn is_interactive(agy_args: &[OsString], stdin_is_tty: bool, stdout_is_tty: bool) -> bool {
    if !stdin_is_tty || !stdout_is_tty {
        return false;
    }
    match scan_agy_args(agy_args) {
        Ok(scanned) => !scanned.non_interactive,
        Err(_) => false,
    }
}

fn extract_model_from_settings_arg(raw: &OsStr) -> Result<Option<String>> {
    if let Some(s) = raw.to_str() {
        let trimmed = s.trim();
        if trimmed.starts_with('{') {
            let v: Value =
                serde_json::from_str(trimmed).context("parse inline --settings JSON")?;
            return extract_model_from_json(&v, "--settings");
        }
    }
    let path = Path::new(raw);
    let text = fs::read_to_string(path)
        .with_context(|| format!("read --settings file {}", path.display()))?;
    let v: Value = serde_json::from_str(&text)
        .with_context(|| format!("parse --settings file {}", path.display()))?;
    extract_model_from_json(&v, "--settings")
}

fn extract_model_from_json(v: &Value, source: &str) -> Result<Option<String>> {
    let Some(obj) = v.as_object() else {
        bail!("{source} must be a JSON object");
    };
    let Some(m) = obj.get("model") else {
        return Ok(None);
    };
    if m.is_null() {
        return Ok(None);
    }
    let Some(s) = m.as_str() else {
        bail!("{source}: \"model\" must be a string");
    };
    let s = s.trim();
    Ok((!s.is_empty()).then(|| s.to_string()))
}

fn read_shared_settings_model(paths: &Paths) -> Result<Option<String>> {
    let path = paths.real.join("settings.json");
    let text = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let v: Value =
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    extract_model_from_json(&v, &path.display().to_string())
}

/// Resolve the target model in precedence order:
/// `--model` -> `--settings` (inline JSON or file) -> shared `settings.json`.
pub fn resolve_model(agy_args: &[OsString], paths: &Paths) -> Result<ResolvedModel> {
    let scanned = scan_agy_args(agy_args)?;
    if let Some(model_res) = scanned.model {
        let model = model_res?;
        let group = classify_model(&model)?;
        return Ok(ResolvedModel {
            model,
            source: "--model".to_string(),
            group,
        });
    }
    let mut settings_model = None;
    for raw in &scanned.settings {
        if let Some(m) = extract_model_from_settings_arg(raw)? {
            settings_model = Some(m);
        }
    }
    if let Some(model) = settings_model {
        let group = classify_model(&model)?;
        return Ok(ResolvedModel {
            model,
            source: "--settings".to_string(),
            group,
        });
    }
    if let Some(model) = read_shared_settings_model(paths)? {
        let group = classify_model(&model)?;
        return Ok(ResolvedModel {
            model,
            source: "settings.json".to_string(),
            group,
        });
    }
    bail!(
        "cannot determine target model: specify --model, pass \"model\" in --settings, or configure \"model\" in {}",
        paths.real.join("settings.json").display()
    )
}

/// Resolve the model for `agy-accounts select [--model M]`.
pub fn resolve_model_override(explicit: Option<&str>, paths: &Paths) -> Result<ResolvedModel> {
    if let Some(raw) = explicit {
        let model = raw.trim();
        if model.is_empty() {
            bail!("--model value must not be empty");
        }
        let group = classify_model(model)?;
        return Ok(ResolvedModel {
            model: model.to_string(),
            source: "--model".to_string(),
            group,
        });
    }
    if let Some(model) = read_shared_settings_model(paths)? {
        let group = classify_model(&model)?;
        return Ok(ResolvedModel {
            model,
            source: "settings.json".to_string(),
            group,
        });
    }
    bail!(
        "cannot determine target model: pass --model or configure \"model\" in {}",
        paths.real.join("settings.json").display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_model_ids_and_display_names() {
        assert_eq!(
            classify_model("gemini-4-neon-high").unwrap(),
            ModelGroup::Gemini
        );
        assert_eq!(
            classify_model("Gemini 4 Neon (XHigh)").unwrap(),
            ModelGroup::Gemini
        );
        assert_eq!(
            classify_model("Orchestrator (Neon)").unwrap(),
            ModelGroup::Gemini
        );
        assert_eq!(
            classify_model("claude-opus-5-5-high").unwrap(),
            ModelGroup::ThirdParty
        );
        assert_eq!(
            classify_model("Claude Sonnet 5.5 (Medium)").unwrap(),
            ModelGroup::ThirdParty
        );
        assert_eq!(classify_model("gpt-5.4").unwrap(), ModelGroup::ThirdParty);
        assert_eq!(classify_model("GPT 5").unwrap(), ModelGroup::ThirdParty);
        assert_eq!(classify_model("o3-mini").unwrap(), ModelGroup::ThirdParty);
        assert!(classify_model("llama-3").is_err());
        assert!(classify_model("").is_err());
        assert!(classify_model("gemini-claude").is_err());
    }

    #[test]
    fn model_precedence_and_prompt_isolation() {
        let home = std::env::temp_dir().join(format!("agy-model-prec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let paths = Paths {
            real_gemini: home.join(".gemini"),
            real: home.join(".gemini/antigravity-cli"),
            #[cfg(target_os = "linux")]
            real_cfg: home.join(".config/antigravity"),
            root: home.join(".agy-accounts"),
            runtime: home.join("run"),
            home: home.clone(),
        };
        fs::create_dir_all(&paths.real).unwrap();
        fs::write(
            paths.real.join("settings.json"),
            r#"{"model":"Gemini 4 Neon (XHigh)"}"#,
        )
        .unwrap();

        let r = resolve_model(&[], &paths).unwrap();
        assert_eq!(r.group, ModelGroup::Gemini);
        assert_eq!(r.source, "settings.json");

        let r = resolve_model(
            &[
                OsString::from("--settings"),
                OsString::from(r#"{"model":"Claude Opus 5.5 (High)"}"#),
            ],
            &paths,
        )
        .unwrap();
        assert_eq!(r.group, ModelGroup::ThirdParty);
        assert_eq!(r.source, "--settings");

        let sf = home.join("session.json");
        fs::write(&sf, r#"{"model":"gpt-5.4"}"#).unwrap();
        let r = resolve_model(
            &[OsString::from("--settings"), sf.as_os_str().to_os_string()],
            &paths,
        )
        .unwrap();
        assert_eq!(r.group, ModelGroup::ThirdParty);
        assert_eq!(r.source, "--settings");

        let r = resolve_model(
            &[
                OsString::from("--settings"),
                OsString::from(r#"{"model":"claude-sonnet-5-5-high"}"#),
                OsString::from("--model"),
                OsString::from("gemini-4-neon-high"),
            ],
            &paths,
        )
        .unwrap();
        assert_eq!(r.group, ModelGroup::Gemini);
        assert_eq!(r.source, "--model");

        // Text after -- or value of -p is not parsed as --model.
        let r = resolve_model(
            &[
                OsString::from("-p"),
                OsString::from("--model"),
                OsString::from("--"),
                OsString::from("--model"),
                OsString::from("claude-sonnet-5-5-high"),
            ],
            &paths,
        )
        .unwrap();
        assert_eq!(r.group, ModelGroup::Gemini);
        assert_eq!(r.source, "settings.json");

        let r = resolve_model(
            &[
                OsString::from("-p"),
                OsString::from("summarize"),
                OsString::from("--model=claude-sonnet-5-5-high"),
            ],
            &paths,
        )
        .unwrap();
        assert_eq!(r.group, ModelGroup::ThirdParty);
        assert_eq!(r.source, "--model");

        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn interactive_detection() {
        assert!(is_interactive(&[], true, true));
        assert!(is_interactive(&[OsString::from("-c")], true, true));
        assert!(is_interactive(
            &[OsString::from("-i"), OsString::from("hello")],
            true,
            true
        ));
        assert!(!is_interactive(&[], false, true));
        assert!(!is_interactive(&[], true, false));
        assert!(!is_interactive(
            &[OsString::from("-p"), OsString::from("hi")],
            true,
            true
        ));
        assert!(!is_interactive(
            &[OsString::from("--output-format"), OsString::from("json")],
            true,
            true
        ));
        assert!(!is_interactive(&[OsString::from("acp")], true, true));
    }
}
