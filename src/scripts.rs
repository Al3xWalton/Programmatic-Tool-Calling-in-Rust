//! Saved scripts: code worth reusing, kept as `<name>.js` with a `<name>.json`
//! sidecar for its description. Scripts get their input as `args` and can
//! call each other as `scripts.<name>(args)`.

use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// A saved script's metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptMeta {
    /// Its name, a JavaScript identifier.
    pub name: String,
    /// What it does and what it returns.
    pub description: String,
    /// What `args` it expects, in free text or as a TypeScript type.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub args: String,
}

/// The directory of saved scripts.
#[derive(Debug, Clone)]
pub struct Scripts {
    dir: PathBuf,
}

impl Scripts {
    /// Scripts kept in `dir`, created on first save.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn check_name(name: &str) -> Result<()> {
        let mut chars = name.chars();
        let ok = chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !ok {
            bail!(
                "a script name must be a JavaScript identifier (letters, digits, _), got {name:?}"
            );
        }
        Ok(())
    }

    /// A script's code, if it exists.
    pub fn source(&self, name: &str) -> Option<String> {
        Self::check_name(name).ok()?;
        std::fs::read_to_string(self.dir.join(format!("{name}.js"))).ok()
    }

    /// Every saved script, by name.
    pub fn list(&self) -> Vec<ScriptMeta> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<ScriptMeta> = entries
            .filter_map(|e| {
                let path = e.ok()?.path();
                if path.extension()? != "js" {
                    return None;
                }
                let name = path.file_stem()?.to_str()?.to_string();
                let meta = std::fs::read_to_string(path.with_extension("json"))
                    .ok()
                    .and_then(|t| serde_json::from_str(&t).ok());
                Some(meta.unwrap_or(ScriptMeta {
                    name,
                    description: String::new(),
                    args: String::new(),
                }))
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// A short listing for the model.
    pub fn listing(&self) -> String {
        let list = self.list();
        if list.is_empty() {
            return "No saved scripts yet. Save one with save_script once a script works.".into();
        }
        list.iter()
            .map(|s| {
                let args = if s.args.is_empty() {
                    String::new()
                } else {
                    format!(" — args: {}", s.args)
                };
                format!("- scripts.{}: {}{args}", s.name, s.description)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}
