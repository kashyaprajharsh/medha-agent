//! Embedded prompt registry with deployment overrides, resolved in order:
//!   1. `$MEDHA_PROMPTS_DIR/<id>.md`         (explicit override dir)
//!   2. `$MEDHA_HOME/prompts/<id>.md`       (personal scope)
//!   3. embedded default                      (shipped in the binary)

use std::path::PathBuf;

/// Stable prompt ids. Use these constants, not string literals at call sites.
pub const COMPACTION_SUMMARY: &str = "compaction_summary";
/// Identity and operating brief used as the system prompt.
pub const SYSTEM_IDENTITY: &str = "system";

const EMBEDDED_COMPACTION_SUMMARY: &str = include_str!("../prompts/compaction_summary.md");
const EMBEDDED_SYSTEM_IDENTITY: &str = include_str!("../prompts/system.md");

fn embedded(id: &str) -> Option<&'static str> {
    match id {
        COMPACTION_SUMMARY => Some(EMBEDDED_COMPACTION_SUMMARY),
        SYSTEM_IDENTITY => Some(EMBEDDED_SYSTEM_IDENTITY),
        _ => None,
    }
}

/// Resolve a prompt by id: runtime override file → embedded default.
/// Returns `None` only for an unknown id (a programming error, since ids are
/// constants in this module).
pub fn get(id: &str) -> Option<String> {
    for dir in override_dirs() {
        let path = dir.join(format!("{id}.md"));
        if let Ok(text) = std::fs::read_to_string(&path) {
            return Some(text);
        }
    }
    embedded(id).map(str::to_owned)
}

/// Convenience accessor for the compaction summary prompt; always resolves
/// (embedded default guarantees a value).
pub fn compaction_summary() -> String {
    get(COMPACTION_SUMMARY).expect("compaction_summary prompt is embedded")
}

/// The system identity / operating brief; always resolves (embedded default).
/// Honors the same runtime override chain, so a deployment can swap the agent's
/// persona by dropping a `system.md` in its prompts dir — no recompile.
pub fn system_identity() -> String {
    render_capabilities(
        &get(SYSTEM_IDENTITY).expect("system prompt is embedded"),
        |_| true,
        false,
    )
}

/// Keep capability-specific guidance beside the base prompt, but only send it
/// when every required tool is exposed, and guidance on asking only to the runs
/// someone can answer. Overrides can use the same markers.
pub fn system_identity_for_tools(
    tools: &std::collections::HashSet<String>,
    unattended: bool,
) -> String {
    render_capabilities(
        &get(SYSTEM_IDENTITY).expect("system prompt is embedded"),
        |name| tools.contains(name),
        unattended,
    )
}

fn render_capabilities(prompt: &str, available: impl Fn(&str) -> bool, unattended: bool) -> String {
    prompt
        .lines()
        .filter_map(|line| {
            if let Some(body) = line.strip_prefix("<!-- attended -->") {
                (!unattended).then_some(body)
            } else if let Some(body) = line.strip_prefix("<!-- unattended -->") {
                unattended.then_some(body)
            } else if let Some(rest) = line.strip_prefix("<!-- tools:") {
                let (requirements, body) = rest.split_once(" -->")?;
                requirements
                    .split(',')
                    .all(|name| available(name.trim()))
                    .then_some(body)
            } else {
                Some(line)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn override_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(d) = std::env::var("MEDHA_PROMPTS_DIR")
        && !d.is_empty()
    {
        dirs.push(PathBuf::from(d));
    }
    if let Some(home) = std::env::var_os("MEDHA_HOME").filter(|home| !home.is_empty()) {
        dirs.push(PathBuf::from(home).join("prompts"));
    } else if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".medha/prompts"));
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_default_resolves_and_has_sections() {
        let p = compaction_summary();
        for section in [
            "## Task",
            "## Instructions to follow",
            "## Current state",
            "## Remaining",
        ] {
            assert!(p.contains(section), "{section}");
        }
        assert!(p.contains("VERBATIM"));
    }

    #[test]
    fn system_prompt_makes_workspace_audits_an_explicit_delegation_case() {
        let prompt = embedded(SYSTEM_IDENTITY).expect("system prompt is embedded");
        assert!(prompt.contains("whole-workspace review or audit"));
        // The mechanism, not one phrasing of it: an audit is delegated as one
        // parallel call, not as a sequence of spawns.
        assert!(prompt.contains("parallel `tasks` call"));
        assert!(prompt.contains("`agent.spawn`"));
        assert!(!prompt.contains("use `background`"));
    }

    #[test]
    fn unknown_id_is_none() {
        assert!(get("no_such_prompt").is_none());
    }
}
