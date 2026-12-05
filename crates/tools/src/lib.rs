//! Tool families and the registry. A `Tool` is a schema-bearing,
//! blast-radius-tagged capability; the `ToolRegistry` implements the kernel's
//! `Executor`, exposing specs and dispatching validated intents to the
//! right tool.

use async_trait::async_trait;
use ignore::WalkBuilder;
use kernel::{BlastRadius, Executor, Observation, ToolCategory, ToolIntent, ToolSpec};

mod agents;
mod browser;
mod checkpoints;
mod documents;
mod edit_match;
mod file_checks;
mod keyless_search;
mod lanes;
mod model_view;
mod outbound;
pub mod outputs;
mod protected_patches;
mod protected_writes;
mod read_revisions;
pub mod search_environment;
mod secret_marks;
mod shell_hints;
mod shown;
mod tool_inventory;
pub use agents::{ParentHandle, SessionHandle};

pub mod hub;
pub mod judge;
pub mod memory_tools;
pub mod project_skill_scan;
pub mod skills;
pub use hub::{LockEntry, SearchResults, SkillHit, SkillLock, Tap, TapStore};
pub use judge::{JudgeOutcome, JudgeRequest, JudgeVerdict, SkillJudge};
use regex::{Regex, RegexBuilder};
use sandbox::WorkspaceSandbox;
use scraper::{Html, Selector};
use serde_json::{Value, json};
use similar::{ChangeTag, TextDiff};
pub use skills::{InstallReport, REFUSED, SkillScope, SkillStore, check_skill_md};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex};

/// A line diff that stops refining after 100 ms: a file rewritten almost whole otherwise takes tens of seconds.
/// The result stays exact, only coarser.
pub fn line_diff<'a>(before: &'a str, after: &'a str) -> TextDiff<'a, 'a, 'a, str> {
    TextDiff::configure()
        .timeout(std::time::Duration::from_millis(100))
        .diff_lines(before, after)
}

/// Build a compact unified-style diff (with a few lines of context) for display.
fn make_diff(path: &str, before: &str, after: &str) -> String {
    let diff = line_diff(before, after);
    let mut out = format!("--- {path}\n+++ {path}\n");
    for change in diff.iter_all_changes() {
        let sign = match change.tag() {
            ChangeTag::Delete => "-",
            ChangeTag::Insert => "+",
            ChangeTag::Equal => " ",
        };
        out.push_str(sign);
        out.push_str(change.value());
        if !change.value().ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// Hard ceiling on any single tool call (defense against stuck tools).
const TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("missing or invalid argument: {0}")]
    Args(String),
    /// A trust-boundary refusal. Callers must not route around this error via a
    /// remote extraction fallback.
    #[error("security policy: {0}")]
    Security(String),
    #[error("{0}")]
    Failed(String),
    #[error("structured tool error")]
    Structured(Value),
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn blast_radius(&self) -> BlastRadius;

    /// Risk of this one call; a tool whose verb is an argument answers per call.
    fn call_radius(&self, _args: &Value) -> BlastRadius {
        self.blast_radius()
    }

    /// Stable identity of state this call changes, or `None` if side-effect free.
    /// Independent of blast radius, so a `Read` tool that mutates replayable
    /// state must override this rather than share the global mutation lane.
    fn mutation_key(&self, _args: &Value) -> Option<String> {
        match self.blast_radius() {
            BlastRadius::Read => None,
            _ => Some("state:*".to_string()),
        }
    }

    /// JSON Schema for the parameters (what the model is told it can pass).
    fn schema(&self) -> Value;
    async fn execute(&self, args: &Value) -> Result<Value, ToolError>;
    fn check_outbound(&self, _args: &Value) -> Result<(), ToolError> {
        Ok(())
    }

    async fn mutation_preflight(&self, _args: &Value) -> Result<(), ToolError> {
        Ok(())
    }

    /// Presentation category surfaces map to a glyph/verb. Defaults from
    /// the blast radius; tools override for a finer class (Search/Web/Vcs/…).
    /// Declared here so surfaces read it, never re-deriving from the tool name.
    fn category(&self) -> ToolCategory {
        match self.blast_radius() {
            BlastRadius::Read => ToolCategory::Read,
            _ => ToolCategory::Write,
        }
    }

    /// The tool's display glyph (one grapheme). Defaults per category; a tool
    /// overrides it to keep a distinct icon. Declared here so surfaces render the
    /// tool's own glyph without holding a name→glyph table.
    fn icon(&self) -> &'static str {
        match self.category() {
            ToolCategory::Read => "◇",
            ToolCategory::Write => "✎",
            ToolCategory::Search => "⌕",
            ToolCategory::Web => "◍",
            ToolCategory::Shell => "❯",
            ToolCategory::Vcs => "⎇",
            ToolCategory::Diagnostic => "⚑",
            ToolCategory::Plan => "☑",
            ToolCategory::Other => "•",
        }
    }

    /// A side-effect-free preview of what this call would do (e.g. a diff or the
    /// command), shown at the human gate. Async so a preview can read the file's
    /// current contents to render a real before→after diff. Default: none.
    async fn preview(&self, _args: &Value) -> Option<String> {
        None
    }

    /// The command these arguments run and where, for an access card. Default: not a command.
    fn command_line(&self, _args: &Value) -> Option<kernel::CommandLine> {
        None
    }

    /// What the model reads for a successful result, when the tool can say it
    /// more compactly than its full payload. The payload itself is kept whole
    /// for people and for the record. Default: the model reads the payload.
    fn model_view(&self, _payload: &Value) -> Option<String> {
        None
    }

    /// Called after redaction, result fitting and durable observation storage.
    fn delivered(&self, _observation: &Observation) {}

    /// See [`kernel::Executor::failed`].
    fn failed(&self, observation: &Observation) -> bool {
        observation.status == kernel::ObsStatus::Error
    }

    fn changed_files(&self, observation: &Observation) -> bool {
        if matches!(
            observation.status,
            kernel::ObsStatus::Denied
                | kernel::ObsStatus::Rejected
                | kernel::ObsStatus::SchemaInvalid
        ) {
            return false;
        }
        if let Some(changed) = observation.payload["changed"].as_bool() {
            return changed;
        }
        matches!(
            self.blast_radius(),
            BlastRadius::ReversibleLocal | BlastRadius::IrreversibleLocal
        )
    }

    /// Hard wall-clock ceiling for one call, default 60s. `None` means the tool
    /// bounds itself — `shell.exec` owns a stricter deadline with process-tree
    /// teardown; `diagnostics` and a crawl legitimately run longer.
    ///
    /// Per call, not per tool: a tool that covers several operations gives each
    /// the ceiling it needs, so merging a slow one in never loosens the bound on
    /// the quick ones beside it.
    fn timeout(&self, _args: &Value) -> Option<std::time::Duration> {
        Some(TOOL_TIMEOUT)
    }
}

/// Cap a rendered diff so a huge change doesn't flood the approval card.
fn cap_preview(s: &str) -> String {
    const MAX_LINES: usize = 60;
    let total = s.lines().count();
    let mut out: Vec<&str> = s.lines().take(MAX_LINES).collect();
    if total > MAX_LINES {
        out.push("…");
        return format!("{}\n(+{} more lines)", out.join("\n"), total - MAX_LINES);
    }
    out.join("\n")
}

/// Run one tool under its own timeout and shape the result into an observation.
/// On timeout the run future is dropped, which for exec-backed tools tears down
/// the whole process group, so nothing is orphaned.
pub(crate) async fn run_tool(tool: &dyn Tool, intent: &ToolIntent) -> Observation {
    let run = tool.execute(&intent.args);
    let result = match tool.timeout(&intent.args) {
        Some(limit) => match tokio::time::timeout(limit, run).await {
            Ok(result) => result,
            Err(_) => {
                return Observation::error(
                    &intent.id,
                    format!(
                        "tool '{}' timed out after {}s",
                        intent.tool,
                        limit.as_secs()
                    ),
                );
            }
        },
        None => run.await,
    };
    match result {
        Ok(mut payload) => {
            let relayed = take_relayed_trust(&mut payload);
            let net_denied = take_net_denied(&mut payload);
            let media = take_media(&mut payload);
            let model_text = tool.model_view(&payload);
            let mut obs = Observation::ok(&intent.id, payload);
            obs.media = media;
            obs.model_text = model_text;
            if let Some(trust) = relayed {
                obs = obs.relaying(trust);
            }
            if net_denied {
                obs = obs.net_denied();
            }
            obs
        }
        Err(ToolError::Structured(mut payload)) => {
            let net_denied = take_net_denied(&mut payload);
            let obs = Observation {
                intent_id: intent.id.clone(),
                status: kernel::ObsStatus::Error,
                payload,
                media: Vec::new(),
                relayed_trust: None,
                net_denied: false,
                model_text: None,
            };
            if net_denied { obs.net_denied() } else { obs }
        }
        Err(ToolError::Args(error)) => {
            let mut observation = Observation::error(&intent.id, error);
            observation.payload["changed"] = json!(false);
            observation
        }
        Err(error) => Observation::error(&intent.id, error.to_string()),
    }
}

/// Key a tool sets to declare the trust of content it is relaying rather than
/// producing. Stripped here: it is provenance for the kernel, not for the model.
pub(crate) const RELAYED_TRUST: &str = "_relayed_trust";

pub(crate) async fn mutation_preflight(
    tool: &dyn Tool,
    intent: &ToolIntent,
) -> Option<Observation> {
    match tool.mutation_preflight(&intent.args).await {
        Ok(()) => None,
        Err(ToolError::Structured(payload)) => {
            let mut observation = Observation::error(&intent.id, "Protected change held");
            observation.payload = payload;
            Some(observation)
        }
        Err(error) => {
            let mut observation = Observation::error(&intent.id, error.to_string());
            observation.payload["changed"] = json!(false);
            Some(observation)
        }
    }
}

fn take_relayed_trust(payload: &mut Value) -> Option<kernel::TrustLabel> {
    let taken = payload.as_object_mut()?.remove(RELAYED_TRUST)?;
    serde_json::from_value(taken).ok()
}

/// Key a tool sets to return images it produced, as artifact references.
/// Stripped here: the kernel routes them to the model as pixels or as a
/// described substitute, and either way the payload the model reads is text.
pub(crate) const MEDIA: &str = "_media";

fn take_media(payload: &mut Value) -> Vec<kernel::MediaPart> {
    payload
        .as_object_mut()
        .and_then(|object| object.remove(MEDIA))
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

/// Key a tool sets when a command failed because the sandbox denied network.
/// Stripped here: it is a signal for the kernel's retry, not for the model.
pub(crate) const NET_DENIED: &str = "_net_denied";

fn take_net_denied(payload: &mut Value) -> bool {
    payload
        .as_object_mut()
        .and_then(|obj| obj.remove(NET_DENIED))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

/// A field the model actually filled. Some models send every field, unused ones as `""`, `null` or `[]`,
/// so a tool choosing its job by a field must not count those.
/// `replace_all` beside `edits` is each edit's own unless it sets one; `edits` still decides the shape.
fn edit_args(args: &Value) -> std::borrow::Cow<'_, Value> {
    if !given(args, "edits")
        || given(args, "old_string")
        || args.get("replace_all") != Some(&Value::Bool(true))
    {
        return std::borrow::Cow::Borrowed(args);
    }
    let mut spread = args.clone();
    if let Some(fields) = spread.as_object_mut() {
        fields.remove("replace_all");
    }
    for edit in spread["edits"].as_array_mut().into_iter().flatten() {
        if let Some(edit) = edit.as_object_mut() {
            edit.entry("replace_all").or_insert(Value::Bool(true));
        }
    }
    std::borrow::Cow::Owned(spread)
}

pub(crate) fn given(args: &Value, key: &str) -> bool {
    match args.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
        Some(_) => true,
    }
}

pub(crate) fn arg_str(args: &Value, key: &str) -> Result<String, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ToolError::Args(format!("expected string '{key}'")))
}

async fn pre_edit_lsp(
    handle: &LspHandle,
    sbx: &WorkspaceSandbox,
    path: &str,
    text: &str,
) -> Option<lsp::DiagnosticBaseline> {
    let manager = handle.lock().ok()?.clone()?;
    if !manager.supports(std::path::Path::new(path)) {
        return None;
    }
    let absolute = sbx.resolve(path).await.ok()?;
    manager
        .diagnostic_baseline(absolute, text.to_string())
        .await
}

async fn post_edit_lsp(
    handle: &LspHandle,
    sbx: &WorkspaceSandbox,
    artifacts: &Arc<dyn kernel::ArtifactStore>,
    path: &str,
    text: &str,
    baseline: Option<lsp::DiagnosticBaseline>,
) -> Option<Value> {
    let manager = handle.lock().ok()?.clone()?;
    if !manager.supports(std::path::Path::new(path)) {
        return None;
    }
    let absolute = sbx.resolve(path).await.ok()?;
    lsp_diagnostic_value(
        manager
            .diagnostics_after_edit(absolute, text.to_string(), baseline)
            .await,
        artifacts,
    )
    .await
    .ok()
}

async fn attach_artifact(
    value: &mut Value,
    bytes: Vec<u8>,
    store: &Arc<dyn kernel::ArtifactStore>,
) {
    let byte_len = bytes.len();
    let Ok(hash) = Arc::clone(store).put_async(bytes).await else {
        return;
    };
    if let Some(object) = value.as_object_mut() {
        object.insert("artifact_hash".into(), Value::String(hash));
        object.insert("artifact_bytes".into(), json!(byte_len));
    }
}

/// Most of one MCP result's images shown to the model; the rest are stored for `read`.
const MCP_IMAGES_SHOWN: usize = 4;

/// An MCP result's images, sized for the conversation and stored: the parts to show, and a line per image.
async fn mcp_images(
    images: Vec<mcp::McpImage>,
    store: &Arc<dyn kernel::ArtifactStore>,
) -> (Vec<kernel::MediaPart>, Vec<String>) {
    use base64::Engine;
    let (mut shown, mut lines) = (Vec::new(), Vec::new());
    for (index, image) in images.into_iter().enumerate() {
        let number = index + 1;
        let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(image.data.trim()) else {
            lines.push(format!("[image {number}: not readable ({})]", image.mime));
            continue;
        };
        let Ok((width, height)) = media::dimensions(&raw) else {
            lines.push(format!(
                "[image {number}: not a picture Medha can read ({})]",
                image.mime
            ));
            continue;
        };
        if shown.len() == MCP_IMAGES_SHOWN {
            match Arc::clone(store).put_async(raw).await {
                Ok(hash) => lines.push(format!(
                    "[image {number}: {width}×{height}, not shown; to see it, read with hash {hash}]"
                )),
                Err(_) => lines.push(format!("[image {number}: {width}×{height}, not shown]")),
            }
            continue;
        }
        let fitted = tokio::task::spawn_blocking(move || media::for_history(raw)).await;
        let Ok(Ok(fitted)) = fitted else {
            lines.push(format!(
                "[image {number}: {width}×{height}, could not be prepared]"
            ));
            continue;
        };
        let (shown_width, shown_height, mime) = (fitted.width, fitted.height, fitted.mime);
        let byte_size = fitted.bytes.len();
        let Ok(hash) = Arc::clone(store).put_async(fitted.bytes).await else {
            lines.push(format!(
                "[image {number}: {width}×{height}, could not be stored]"
            ));
            continue;
        };
        lines.push(format!(
            "[image {number}: {width}×{height} shown at {shown_width}×{shown_height}]"
        ));
        shown.push(kernel::MediaPart {
            mime_type: mime.to_string(),
            source: kernel::MediaSource::Artifact(hash),
            label: Some(format!("image {number}")),
            width: Some(shown_width),
            height: Some(shown_height),
            byte_size: Some(byte_size),
            provider_state: Vec::new(),
        });
    }
    (shown, lines)
}

async fn lsp_query_value<T: serde::Serialize>(
    report: lsp::QueryReport<T>,
    artifacts: &Arc<dyn kernel::ArtifactStore>,
) -> Result<Value, ToolError> {
    let artifact = match &report {
        lsp::QueryReport::Ready {
            server,
            root,
            sources,
            warnings,
            items,
            overflow,
            total,
            truncated: true,
        } => serde_json::to_vec(&json!({
            "server": server,
            "root": root,
            "sources": sources,
            "warnings": warnings,
            "items": items,
            "overflow": overflow,
            "total": total
        }))
        .ok(),
        _ => None,
    };
    let mut value =
        serde_json::to_value(report).map_err(|error| ToolError::Failed(error.to_string()))?;
    if let Some(bytes) = artifact {
        attach_artifact(&mut value, bytes, artifacts).await;
    }
    Ok(value)
}

async fn lsp_diagnostic_value(
    report: lsp::DiagnosticReport,
    artifacts: &Arc<dyn kernel::ArtifactStore>,
) -> Result<Value, ToolError> {
    let artifact = match &report {
        lsp::DiagnosticReport::Fresh {
            server,
            root,
            sources,
            warnings,
            path,
            version,
            diagnostics,
            overflow,
            total,
            introduced,
            resolved,
            truncated: true,
        } => serde_json::to_vec(&json!({
            "server": server,
            "root": root,
            "sources": sources,
            "warnings": warnings,
            "path": path,
            "version": version,
            "diagnostics": diagnostics,
            "overflow": overflow,
            "total": total,
            "introduced": introduced,
            "resolved": resolved
        }))
        .ok(),
        _ => None,
    };
    let mut value =
        serde_json::to_value(report).map_err(|error| ToolError::Failed(error.to_string()))?;
    if let Some(bytes) = artifact {
        attach_artifact(&mut value, bytes, artifacts).await;
    }
    Ok(value)
}

/// Every read-only language-server query behind one `op`. They differ only in
/// which request is sent, and all carry the same blast radius, so nine tools
/// bought nothing and cost the model nine descriptions to choose between.
/// Starting a server stays separate: that spawns a process.
struct Lsp {
    manager: Arc<lsp::LspManager>,
    sbx: Arc<WorkspaceSandbox>,
    artifacts: Arc<dyn kernel::ArtifactStore>,
}

struct LspStart {
    manager: Arc<lsp::LspManager>,
    sbx: Arc<WorkspaceSandbox>,
}

#[async_trait]
impl Tool for LspStart {
    fn name(&self) -> &str {
        "lsp.start"
    }
    fn description(&self) -> &str {
        "Approve and start the configured language server for a source file. Built-in servers \
         start lazily without this; project-defined commands require this human-gated action once \
         per session/root. Pass `install: true` when a report says the server's binary is missing \
         and Medha can fetch it — that downloads it into Medha's own directory first. Offer that \
         rather than silently falling back to text search: the user should know why code \
         intelligence is unavailable."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::External
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Diagnostic
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Source file selecting the configured server and project root" },
                "server": { "type": "string", "description": "Server id; required only when multiple project-defined servers match" },
                "install": { "type": "boolean", "description": "Fetch the server's binary first if Medha can (default false)" }
            },
            "required": ["path"]
        })
    }
    async fn preview(&self, args: &Value) -> Option<String> {
        let path = args.get("path")?.as_str()?;
        let server = args.get("server").and_then(Value::as_str);
        let absolute = self.sbx.resolve(path).await.ok()?;
        let preview = self.manager.start_preview_for(absolute, server).ok()?;
        let mut text = format!(
            "start language server '{}' in {}\ncommand: {}",
            preview.server,
            preview.root.display(),
            preview.command.join(" ")
        );
        // The install runs a package manager, so the approval has to show
        // exactly what will be fetched and where it lands.
        if args.get("install").and_then(Value::as_bool) == Some(true)
            && let Some((program, arguments)) = lsp::install_command(&preview.server)
        {
            text.push_str(&format!(
                "\n\nfirst install it:\n$ {program} {}\ninto {}",
                arguments.join(" "),
                lsp::server_install_dir()
                    .map(|dir| dir.display().to_string())
                    .unwrap_or_default()
            ));
        }
        Some(text)
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let path = arg_str(args, "path")?;
        let server = args.get("server").and_then(Value::as_str);
        let absolute = self
            .sbx
            .resolve(&path)
            .await
            .map_err(|error| ToolError::Failed(error.to_string()))?;
        let preview = self
            .manager
            .start_preview_for(&absolute, server)
            .map_err(|error| ToolError::Failed(error.to_string()))?;
        let mut installed = None;
        if args.get("install").and_then(Value::as_bool) == Some(true) {
            let target = preview.server;
            installed = Some(
                lsp::install_server(&target, self.manager.install_timeout())
                    .await
                    .map_err(|error| ToolError::Failed(error.to_string()))?,
            );
        }
        let mut status = serde_json::to_value(
            self.manager
                .approve_and_start_for(absolute, server)
                .await
                .map_err(|error| ToolError::Failed(error.to_string()))?,
        )
        .map_err(|error| ToolError::Failed(error.to_string()))?;
        if let Some(note) = installed
            && let Some(object) = status.as_object_mut()
        {
            object.insert("installed".into(), Value::String(note));
        }
        Ok(status)
    }
}

#[async_trait]
impl Tool for Lsp {
    fn name(&self) -> &str {
        "lsp"
    }

    fn description(&self) -> &str {
        "Compiler-accurate code intelligence from the language server, selected by `op`: \
         `definition` and `implementation` resolve a symbol at a position; `references` \
         finds its use sites; `hover` returns its type and docs; `document_symbols` \
         outlines one file and `symbols` searches the project by name; `call_hierarchy` \
         walks callers or callees; `diagnostics` returns one file's fresh errors; \
         `status` reports which servers are running. Position ops take `path` + `line` \
         (1-based) and optional `character`. Prefer `code` or `diagnostics` when you \
         have a name rather than a position — they work without a server; this is the \
         precise layer once one is running."
    }

    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }

    fn category(&self) -> ToolCategory {
        ToolCategory::Diagnostic
    }

    fn schema(&self) -> Value {
        let mut properties = lsp_position_schema();
        properties["op"] = json!({
            "type": "string",
            "enum": ["definition", "references", "implementation", "hover",
                     "document_symbols", "symbols", "call_hierarchy", "diagnostics", "status"],
        });
        properties["query"] = json!({
            "type": "string",
            "description": "symbols: the symbol name to search for"
        });
        properties["include_declaration"] = json!({
            "type": "boolean",
            "description": "references: include the declaration (default true)"
        });
        properties["direction"] = json!({
            "type": "string",
            "enum": ["incoming", "outgoing"],
            "description": "call_hierarchy: incoming = callers (default), outgoing = callees"
        });
        json!({ "type": "object", "properties": properties, "required": ["op"] })
    }

    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let op = arg_str(args, "op")?;
        if op == "status" {
            // Sessions alone cannot answer "why was that a text match" — servers
            // start lazily, so an empty list means either "nothing asked yet" or
            // "nothing installed". The inventory separates the two.
            return Ok(json!({
                "servers": self.manager.status().await,
                "available": self.manager.inventory(),
            }));
        }
        let path = arg_str(args, "path")
            .map_err(|_| ToolError::Args(format!("lsp op '{op}' requires 'path'")))?;
        let absolute = self
            .sbx
            .resolve(&path)
            .await
            .map_err(|error| ToolError::Failed(error.to_string()))?;
        if op == "diagnostics" {
            return lsp_diagnostic_value(self.manager.diagnostics(absolute).await, &self.artifacts)
                .await;
        }
        // Each request returns its own report type, so the shared serializer is
        // applied per arm rather than to one merged value.
        match op.as_str() {
            "document_symbols" => {
                lsp_query_value(
                    self.manager.document_symbols(absolute).await,
                    &self.artifacts,
                )
                .await
            }
            "symbols" => {
                let name = arg_str(args, "query")
                    .map_err(|_| ToolError::Args("lsp op 'symbols' requires 'query'".into()))?;
                lsp_query_value(
                    self.manager.workspace_symbols(absolute, &name).await,
                    &self.artifacts,
                )
                .await
            }
            "definition" => {
                lsp_query_value(
                    self.manager.definition(absolute, lsp_position(args)?).await,
                    &self.artifacts,
                )
                .await
            }
            "implementation" => {
                lsp_query_value(
                    self.manager
                        .implementations(absolute, lsp_position(args)?)
                        .await,
                    &self.artifacts,
                )
                .await
            }
            "hover" => {
                lsp_query_value(
                    self.manager.hover(absolute, lsp_position(args)?).await,
                    &self.artifacts,
                )
                .await
            }
            "references" => {
                let include = args
                    .get("include_declaration")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                lsp_query_value(
                    self.manager
                        .references(absolute, lsp_position(args)?, include)
                        .await,
                    &self.artifacts,
                )
                .await
            }
            "call_hierarchy" => {
                let outgoing = args.get("direction").and_then(Value::as_str) == Some("outgoing");
                lsp_query_value(
                    self.manager
                        .call_hierarchy(absolute, lsp_position(args)?, outgoing)
                        .await,
                    &self.artifacts,
                )
                .await
            }
            other => Err(ToolError::Args(format!(
                "unknown lsp op '{other}'; expected one of definition, references, \
                 implementation, hover, document_symbols, symbols, call_hierarchy, \
                 diagnostics, status"
            ))),
        }
    }
}

fn lsp_position(args: &Value) -> Result<lsp::Position, ToolError> {
    let line = args
        .get("line")
        .and_then(Value::as_u64)
        .filter(|line| *line > 0)
        .ok_or_else(|| ToolError::Args("expected 1-based integer 'line'".into()))?;
    let character = args.get("character").and_then(Value::as_u64).unwrap_or(0);
    Ok(lsp::Position {
        line: (line - 1)
            .try_into()
            .map_err(|_| ToolError::Args("'line' is too large".into()))?,
        character: character
            .try_into()
            .map_err(|_| ToolError::Args("'character' is too large".into()))?,
    })
}

fn lsp_position_schema() -> Value {
    json!({
        "path": { "type": "string", "description": "Workspace-relative supported source file" },
        "line": { "type": "integer", "minimum": 1, "description": "1-based source line" },
        "character": { "type": "integer", "minimum": 0, "description": "0-based UTF-16 character offset (default 0)" }
    })
}

struct McpStatus {
    manager: Arc<mcp::McpManager>,
}

#[async_trait]
impl Tool for McpStatus {
    fn name(&self) -> &str {
        "mcp.status"
    }
    fn description(&self) -> &str {
        "Show configured MCP servers and whether each is needs_approval, connecting, ready, or failed, with tool counts."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Diagnostic
    }
    fn schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }
    async fn execute(&self, _args: &Value) -> Result<Value, ToolError> {
        // A server the user switched off is theirs to see in settings, not the agent's to know of.
        let mut servers = self.manager.status().await;
        servers.retain(|server| server.state != mcp::ServerState::Disabled);
        Ok(json!({ "servers": servers }))
    }
}

struct McpStart {
    manager: Arc<mcp::McpManager>,
}

#[async_trait]
impl Tool for McpStart {
    fn name(&self) -> &str {
        "mcp.start"
    }
    fn description(&self) -> &str {
        "Approve and start a configured MCP server so its tools become callable. Project-defined servers require this once per session."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::External
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Diagnostic
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "server": { "type": "string", "description": "Configured MCP server id" }
            },
            "required": ["server"]
        })
    }
    async fn preview(&self, args: &Value) -> Option<String> {
        let server = args.get("server")?.as_str()?;
        let preview = self.manager.start_preview(server).await.ok()?;
        Some(format!(
            "start MCP server '{}'\n{}: {}",
            preview.server, preview.transport, preview.target
        ))
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let server = arg_str(args, "server")?;
        serde_json::to_value(
            self.manager
                // `None`: a model-invoked tool must never open a browser. A
                // server needing sign-in reports that state for the user to act on.
                .approve_and_connect(&server, None)
                .await
                .map_err(|error| ToolError::Failed(error.to_string()))?,
        )
        .map_err(|error| ToolError::Failed(error.to_string()))
    }
}

pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
    /// The workspace sandbox, kept so the executor can report its containment
    /// level to the kernel's trust-flow escalation. `None` for a bare
    /// registry built via [`ToolRegistry::new`].
    sandbox: Option<Arc<WorkspaceSandbox>>,
    /// Shared owned-process table giving cancellation a stable process-tree kill
    /// handle, plus a bounded TTL/LRU cache of recent settled output.
    tasks: Option<Arc<TaskTable>>,
    task_records: Option<std::path::PathBuf>,
    /// Live web-search configuration shared with the `web.*` tools. The TUI's
    /// `/search` writes it; the tools read it per call, so a provider change
    /// takes effect mid-session. Defaults to keyless search.
    search: SearchHandle,
    /// The surface's question-asker, populated by `main` per surface (TUI vs
    /// headless). `None` inside = no interactive user → `clarify` reports skipped.
    clarify: ClarifyHandle,
    /// Shared optional LSP manager. File mutation tools retain this handle so
    /// registering LSP after the default registry is built updates all of them.
    lsp: LspHandle,
    /// Optional MCP host. Its tools are projected dynamically each turn (so a
    /// server that connects mid-session appears without rebuilding the registry).
    mcp: Option<Arc<mcp::McpManager>>,
    skills: Option<Arc<SkillStore>>,
    artifacts: Option<Arc<dyn kernel::ArtifactStore>>,
    /// The executor a child inherits from — this registry itself, installed
    /// after the kernel is built. A child's tools are narrowed from it.
    agent_parent: ParentHandle,
    agent_session: SessionHandle,
    /// Set by the kernel: whether an image can reach the model at all.
    images_reach_model: Arc<std::sync::atomic::AtomicBool>,
    /// The memory index a memory change goes into once the kernel has logged it.
    memory: Option<Arc<memory::MemoryProjection>>,
}

/// Shared handle to the surface's question-asker. `main` sets it after building
/// the registry (TUI → an interactive asker; headless → left `None`).
pub type ClarifyHandle = Arc<Mutex<Option<Arc<dyn kernel::Asker>>>>;
type LspHandle = Arc<Mutex<Option<Arc<lsp::LspManager>>>>;

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
            sandbox: None,
            tasks: None,
            task_records: None,
            search: Arc::new(Mutex::new(SearchSettings::default())),
            clarify: Arc::new(Mutex::new(None)),
            lsp: Arc::new(Mutex::new(None)),
            mcp: None,
            skills: None,
            artifacts: None,
            agent_parent: Arc::new(Mutex::new(None)),
            agent_session: Arc::new(Mutex::new(None)),
            images_reach_model: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            memory: None,
        }
    }

    /// The shared search-settings handle. `main` populates it from the user's
    /// config after building the registry and hands a clone to the TUI, so the
    /// web tools and `/search` all read and write the same settings.
    pub fn search_handle(&self) -> SearchHandle {
        self.search.clone()
    }

    /// The shared clarify-asker handle. `main` sets it to the surface's asker
    /// after building the registry; left `None` for headless (no interactive user).
    pub fn clarify_handle(&self) -> ClarifyHandle {
        self.clarify.clone()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) -> &mut Self {
        self.tools.insert(tool.name().to_string(), tool);
        self
    }

    /// Enable code intelligence and expose its explicit status/diagnostic
    /// tools. Existing file mutation tools immediately begin attaching fresh
    /// post-edit diagnostic reports through the shared handle.
    pub fn register_lsp(&mut self, manager: Arc<lsp::LspManager>) -> &mut Self {
        *self.lsp.lock().expect("LSP handle lock poisoned") = Some(manager.clone());
        if let Some(sbx) = self.sandbox.clone() {
            let Some(artifacts) = self.artifacts.clone() else {
                return self;
            };
            self.register(Arc::new(LspStart {
                manager: manager.clone(),
                sbx: sbx.clone(),
            }));
            self.register(Arc::new(Lsp {
                manager,
                sbx,
                artifacts,
            }));
        }
        self
    }

    /// Enable the MCP host. Its discovered tools are projected via `specs()` and
    /// dispatched via `execute()`; `mcp.status`/`mcp.start` control the servers.
    pub fn register_mcp(&mut self, manager: Arc<mcp::McpManager>) -> &mut Self {
        self.mcp = Some(manager.clone());
        self.register(Arc::new(McpStatus {
            manager: manager.clone(),
        }));
        self.register(Arc::new(McpStart { manager }));
        self
    }

    /// Enable `agent.spawn`. The control plane is built before the kernel (the
    /// kernel owns this registry), so the parent executor is installed later via
    /// the returned handle — see [`Self::agent_parent_handle`].
    pub fn register_agents(
        &mut self,
        control: Arc<orchestrator::AgentControl>,
        max_turns: u32,
    ) -> &mut Self {
        let root = agents::Delegate::new(
            &control,
            Arc::clone(&self.agent_parent),
            max_turns.max(1),
            Arc::clone(&self.agent_session),
        );
        for tool in root.tools_for_root() {
            self.register(tool);
        }
        // A child's copy of these is built the same way, addressed at itself.
        // Without it a child holds the root's, and every path it derives is the
        // root's — so the depth limit reads zero forever.
        control.install_delegation(Arc::new(root));
        self
    }

    /// Handle for the session background reports belong to. `main` fills it once
    /// the session id exists.
    pub fn agent_session_handle(&self) -> SessionHandle {
        Arc::clone(&self.agent_session)
    }

    /// Handle for installing the executor children inherit from. `main` fills it
    /// with the finished registry once the kernel exists.
    pub fn agent_parent_handle(&self) -> ParentHandle {
        Arc::clone(&self.agent_parent)
    }

    /// The names of every registered tool — used to validate a skill's
    /// `required_tools` against what this session can actually call.
    pub fn tool_names(&self) -> std::collections::HashSet<String> {
        self.tools.keys().cloned().collect()
    }

    /// Register the skill tools over the given store. Include the skill tools
    /// themselves in the frozen static capability set, while consulting MCP's
    /// live catalogue for availability on every skill call.
    pub fn register_skills(&mut self, store: Arc<SkillStore>) -> &mut Self {
        self.skills = Some(store.clone());
        let mut names = self.tool_names();
        names.extend(["skill", "skill.save"].map(String::from));
        let known = Arc::new(names);
        let catalog = Arc::new(skills::SkillToolCatalog::new(known, self.mcp.clone()));
        self.register(Arc::new(skills::SkillTool::new(
            store.clone(),
            catalog.clone(),
        )));
        self.register(Arc::new(skills::SkillSave { store, catalog }));
        self
    }

    /// Trust fields arrive kernel-injected at dispatch.
    pub fn register_memory(&mut self, store: Arc<memory::MemoryProjection>) -> &mut Self {
        self.register_memory_configured(
            store,
            memory::recall::DEFAULT_K3_BUDGET_TOKENS,
            memory::recall::DEFAULT_STALE_AFTER_DAYS,
        )
    }

    pub fn register_memory_configured(
        &mut self,
        store: Arc<memory::MemoryProjection>,
        budget_tokens: u32,
        stale_after_days: u32,
    ) -> &mut Self {
        self.memory = Some(store.clone());
        self.register(Arc::new(memory_tools::Memory::new(
            store,
            budget_tokens,
            stale_after_days,
        )));
        self
    }

    /// The folder under which each chat keeps a record of the commands it left running.
    pub fn keep_task_records_in(&mut self, root: std::path::PathBuf) {
        self.task_records = Some(root);
    }

    pub fn register_session_search(
        &mut self,
        log: Arc<store::SqliteLog>,
        artifacts: Arc<dyn kernel::ArtifactStore>,
    ) -> &mut Self {
        self.register(Arc::new(memory_tools::SessionsSearch { log, artifacts }));
        self
    }

    /// Convenience: a registry with the default fs + shell + search/edit tools,
    /// plus `read_artifact` over the given artifact store.
    pub fn with_workspace(
        sandbox: Arc<WorkspaceSandbox>,
        artifacts: Arc<dyn kernel::ArtifactStore>,
    ) -> Self {
        let mut r = Self::new();
        r.sandbox = Some(sandbox.clone());
        r.artifacts = Some(artifacts.clone());
        // What `read` showed, so `write` and `edit` know read output pasted back.
        let shown = shown::ShownPages::default();
        r.register(Arc::new(Read {
            text: FsRead {
                sbx: sandbox.clone(),
                shown: shown.clone(),
            },
            image: ImageView {
                sbx: sandbox.clone(),
                artifacts: artifacts.clone(),
            },
            artifact: ReadArtifact {
                store: artifacts.clone(),
            },
            count: WordCount {
                sbx: sandbox.clone(),
            },
            page: browser::find_browser().map(|browser| browser::BrowserScreenshot {
                sbx: sandbox.clone(),
                artifacts: artifacts.clone(),
                browser,
            }),
            images_reach_model: r.images_reach_model.clone(),
        }));
        r.register(Arc::new(FsWrite {
            sbx: sandbox.clone(),
            pins: Default::default(),
            lsp: r.lsp.clone(),
            artifacts: artifacts.clone(),
            shown: shown.clone(),
        }));
        r.register(Arc::new(Edit {
            replace: FsEdit {
                sbx: sandbox.clone(),
                pins: Default::default(),
                lsp: r.lsp.clone(),
                artifacts: artifacts.clone(),
                shown: shown.clone(),
            },
            many: MultiEdit {
                sbx: sandbox.clone(),
                pins: Default::default(),
                lsp: r.lsp.clone(),
                artifacts: artifacts.clone(),
                shown,
            },
        }));
        r.register(Arc::new(Ls {
            flat: FsList {
                sbx: sandbox.clone(),
            },
            tree: Tree {
                sbx: sandbox.clone(),
            },
        }));
        r.register(Arc::new(Grep {
            sbx: sandbox.clone(),
            store: artifacts.clone(),
        }));
        r.register(Arc::new(Glob {
            sbx: sandbox.clone(),
        }));
        r.register(Arc::new(Code::new(sandbox.clone(), Arc::clone(&r.lsp))));
        r.register(Arc::new(Git {
            sbx: sandbox.clone(),
        }));
        r.register(Arc::new(Diagnostics {
            sbx: sandbox.clone(),
        }));
        // Owned-process facility: shell commands never detach. Admission is
        // reserved before spawn; cancellation has a stable whole-tree kill
        // handle, and only a bounded TTL/LRU tail remains after settlement.
        let tasks = Arc::new(TaskTable::default());
        r.tasks = Some(tasks.clone());
        r.register(Arc::new(ShellExec::new(sandbox, tasks.clone())));
        // `task.list` is not registered: `task.output` with no `task_id` runs
        // the identical expression, so it was two names for one answer.
        r.register(Arc::new(TaskOutput {
            tasks: tasks.clone(),
        }));
        r.register(Arc::new(TaskControl { tasks }));
        r.register(Arc::new(Web::new(r.search.clone())));
        r.register(Arc::new(Clarify {
            asker: r.clarify.clone(),
        }));
        r.register(Arc::new(UpdatePlan));
        r
    }

    /// Rebind workspace tools without widening the registry's capabilities.
    pub fn rebase(&self, sandbox: Arc<WorkspaceSandbox>) -> Option<Self> {
        // A registry with no workspace has nothing to rebase, and inventing an
        // artifact store here would give the child a place to write that the
        // parent cannot read.
        let artifacts = self.artifacts.clone()?;
        let project_skills = sandbox.root().join(".medha/skills");
        let mut fresh = Self::with_workspace(sandbox, artifacts);
        // Re-registered rather than copied: the `lsp.*` tools hold a sandbox
        // too, so carrying them over would reintroduce the parent's root
        // through the back door. The manager itself is shared — it keys clients
        // by project root, so the worktree gets its own without being told to.
        if let Some(manager) = self.lsp.lock().ok().and_then(|slot| slot.clone()) {
            fresh.register_lsp(manager);
        }
        fresh.mcp = self.mcp.clone();
        // Shared handles, not clones of their contents: `/search` and the
        // surface's asker must keep working for a child, and a snapshot would
        // silently stop tracking the moment the user changed either.
        fresh.search = Arc::clone(&self.search);
        fresh.clarify = Arc::clone(&self.clarify);
        fresh.agent_parent = Arc::clone(&self.agent_parent);
        fresh.agent_session = Arc::clone(&self.agent_session);
        for (name, tool) in &self.tools {
            // Preserve tools already rebound to the new root.
            if !fresh.tools.contains_key(name) {
                fresh.tools.insert(name.clone(), Arc::clone(tool));
            }
        }
        if let Some(skills) = &self.skills {
            fresh.register_skills(Arc::new(skills.rebase(project_skills)));
        }
        Some(fresh)
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Executor for ToolRegistry {
    async fn prepare_effect(&self, intent: &ToolIntent) -> Result<Value, Observation> {
        if intent.tool != "shell.exec" {
            return Ok(Value::Null);
        }
        let Some(sandbox) = &self.sandbox else {
            return Ok(Value::Null);
        };
        checkpoints::prepare(sandbox, &intent.args)
            .await
            .map_err(|error| Observation {
                intent_id: intent.id.clone(),
                status: kernel::ObsStatus::Error,
                payload: error,
                media: vec![],
                relayed_trust: None,
                net_denied: false,
                model_text: None,
            })
    }
    async fn finish_effect(
        &self,
        intent: &ToolIntent,
        preparation: &Value,
        observation: &mut Observation,
    ) {
        if intent.tool != "shell.exec" {
            return;
        }
        if preparation["checkpoint"].is_string()
            && let Some(sandbox) = &self.sandbox
        {
            checkpoints::finish(sandbox, observation).await;
        }
        // What undo cannot restore is said where the model and the person both read it.
        let notes = [
            &preparation["_checkpoint_note"],
            &observation.payload["_checkpoint_note"],
        ];
        let note = notes
            .iter()
            .filter_map(|note| note.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if !note.is_empty() {
            observation.payload["backup_note"] = json!(note);
            if let Some(text) = &mut observation.model_text {
                text.push_str(&format!("\n\nBackup: {note}"));
            }
        }
        if let Some(payload) = observation.payload.as_object_mut() {
            payload.remove("_checkpoint_note");
        }
    }
    async fn tool_inventory(
        &self,
        previous_sources: &std::collections::BTreeMap<String, String>,
    ) -> kernel::tool_snapshot::ToolInventory {
        tool_inventory::collect(self, previous_sources).await
    }

    fn specs(&self) -> Vec<ToolSpec> {
        // A question no one can answer is not offered.
        let unanswered = self
            .clarify
            .lock()
            .ok()
            .and_then(|asker| asker.clone())
            .is_some_and(|asker| !asker.available());
        let mut specs: Vec<ToolSpec> = self
            .tools
            .values()
            .filter(|t| !(unanswered && t.name() == "clarify"))
            .map(|t| ToolSpec {
                name: t.name().to_string(),
                description: t.description().to_string(),
                schema: t.schema(),
                blast_radius: t.blast_radius(),
                category: t.category(),
                icon: t.icon().to_string(),
            })
            .collect();
        // MCP tools are dynamic (a server may connect mid-session) and untrusted:
        // exposed as External so every call routes through the human gate.
        if let Some(mcp) = &self.mcp {
            specs.extend(mcp.tool_specs().into_iter().map(|t| ToolSpec {
                name: t.name,
                description: t.description,
                schema: t.schema,
                blast_radius: BlastRadius::External,
                category: ToolCategory::Other,
                icon: "•".to_string(),
            }));
        }
        specs.sort_by(|a, b| a.name.cmp(&b.name)); // stable exposure order
        specs
    }

    fn blast_radius(&self, tool: &str) -> Option<BlastRadius> {
        if mcp::McpManager::is_mcp_tool(tool) {
            return Some(BlastRadius::External);
        }
        self.tools.get(tool).map(|t| t.blast_radius())
    }

    fn call_radius(&self, intent: &ToolIntent) -> Option<BlastRadius> {
        match self.tools.get(&intent.tool) {
            Some(tool) => Some(tool.call_radius(&intent.args)),
            None => self.blast_radius(&intent.tool),
        }
    }

    fn category(&self, tool: &str) -> Option<ToolCategory> {
        if mcp::McpManager::is_mcp_tool(tool) {
            return Some(ToolCategory::Other);
        }
        self.tools.get(tool).map(|t| t.category())
    }

    fn mutation_key(&self, intent: &ToolIntent) -> Option<String> {
        if mcp::McpManager::is_mcp_tool(&intent.tool) {
            // MCP calls cross a process/trust boundary and may mutate state even
            // when a remote server's schema does not say so: only a tool marked
            // read-only, on a server the user lets overlap, runs beside others.
            let reads = self
                .mcp
                .as_ref()
                .is_some_and(|mcp| mcp.reads_only(&intent.tool));
            return (!reads).then(|| kernel::write_lanes::WHOLE.to_string());
        }
        self.tools
            .get(&intent.tool)
            .and_then(|tool| tool.mutation_key(&intent.args))
    }

    fn containment(&self) -> kernel::Containment {
        self.sandbox
            .as_ref()
            .map(|s| s.containment())
            .unwrap_or(kernel::Containment::None)
    }

    fn background_tasks(&self) -> Vec<kernel::BackgroundTask> {
        self.tasks.as_ref().map(|t| t.info()).unwrap_or_default()
    }

    fn task_endings(
        &self,
        session: &str,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<kernel::TaskEnd>> {
        let tasks = self.tasks.as_ref()?;
        let endings = tasks.take_endings()?;
        if let (Some(root), Some(sbx)) = (&self.task_records, &self.sandbox) {
            tasks.resume_running(root.join(session), sbx.clone());
        }
        Some(endings)
    }

    fn send_to_background(&self) -> bool {
        self.tasks
            .as_ref()
            .is_some_and(|tasks| tasks.send_to_background())
    }

    fn end_tasks(&self) {
        if let Some(tasks) = &self.tasks {
            tasks.end_chat();
        }
    }

    fn images_reach_model(&self, reach: bool) {
        self.images_reach_model
            .store(reach, std::sync::atomic::Ordering::Relaxed);
    }

    async fn named_outputs(&self, text: &str, since: f64) -> Vec<serde_json::Value> {
        match &self.sandbox {
            Some(sbx) => outputs::named(sbx, text, since).await,
            None => Vec::new(),
        }
    }

    async fn grant_network(
        &self,
        detail: Option<&str>,
        escalated: bool,
    ) -> kernel::NetworkDecision {
        match self.sandbox.as_ref() {
            Some(sbx) => sbx.request_network(detail, escalated).await,
            None => kernel::NetworkDecision::Deny,
        }
    }

    async fn call_containment(&self, intent: &ToolIntent) -> kernel::Containment {
        let outside = self.category(&intent.tool) == Some(ToolCategory::Web)
            || browser::needs_network(&intent.args)
            || (mcp::McpManager::is_mcp_tool(&intent.tool)
                && match &self.mcp {
                    Some(manager) => manager.remote_call(&intent.tool).await.unwrap_or(true),
                    None => true,
                });
        if outside {
            kernel::Containment::None
        } else {
            self.containment()
        }
    }

    fn missing_access(&self, intent: &ToolIntent) -> Result<kernel::ExecutionAccess, String> {
        if intent.tool == "read" {
            let sbx = self
                .sandbox
                .as_ref()
                .ok_or("browser workspace is unavailable")?;
            return Ok(kernel::ExecutionAccess {
                network: browser::needs_network(&intent.args) && sbx.denies_network(),
                ..Default::default()
            });
        }
        if intent.tool != "shell.exec" {
            return Ok(Default::default());
        }
        let sbx = self
            .sandbox
            .as_ref()
            .ok_or("shell workspace is unavailable")?;
        let plan = ShellPlan::parse(&intent.args, sbx).map_err(|error| error.to_string())?;
        sbx.missing_execution_access(&plan.access)
    }

    async fn grant_access(
        &self,
        access: &kernel::ExecutionAccess,
        ask: &kernel::AccessAsk,
        escalated: bool,
    ) -> Result<kernel::NetworkDecision, String> {
        let sbx = self
            .sandbox
            .as_ref()
            .ok_or("shell workspace is unavailable")?;
        sbx.permission_manager()
            .request_execution_access(access, ask, escalated)
            .await
            .map_err(|error| error.to_string())
    }

    fn allows_network_retry(&self, intent: &ToolIntent) -> bool {
        intent.tool != "shell.exec"
    }

    async fn check_outbound(&self, intent: &ToolIntent) -> Result<(), String> {
        if mcp::McpManager::is_mcp_tool(&intent.tool) {
            return self
                .mcp
                .as_ref()
                .ok_or("MCP is unavailable")?
                .check_outbound(&intent.tool, &intent.args)
                .await
                .map_err(|error| error.to_string());
        }
        self.tools
            .get(&intent.tool)
            .map_or(Ok(()), |tool| tool.check_outbound(&intent.args))
            .map_err(|error| error.to_string())
    }

    async fn execute(&self, intent: &ToolIntent) -> Observation {
        let run = async {
            if mcp::McpManager::is_mcp_tool(&intent.tool) {
                let Some(mcp) = &self.mcp else {
                    return Observation::denial(
                        &intent.id,
                        format!("unknown tool '{}'", intent.tool),
                    );
                };
                return match mcp.call(&intent.tool, &intent.args).await {
                    Ok(mut out) => {
                        let images = std::mem::take(&mut out.images);
                        // Bound what reaches the model; the full result is preserved
                        // losslessly in the artifact store rather than discarded.
                        let cap = mcp.max_text_chars();
                        let cut = out.text.char_indices().nth(cap).map(|(index, _)| index);
                        let mut payload = json!({
                            "server": out.server,
                            "tool": out.tool,
                            "content": cut.map_or(out.text.as_str(), |index| &out.text[..index]),
                            "truncated": cut.is_some(),
                        });
                        // The screen draws the whole result; the model reads only the text above.
                        if let Some(resource) = &out.screen {
                            payload[kernel::TOOL_SCREEN_FIELD] = json!({
                                "server": out.server,
                                "tool": out.tool,
                                "resource": resource,
                                "identity": out.identity,
                                "input": intent.args,
                                "result": out.result,
                            });
                        }
                        if let (Some(_), Some(store)) = (cut, &self.artifacts) {
                            attach_artifact(&mut payload, out.text.into_bytes(), store).await;
                        }
                        // A server's images reach the model sized like any other tool's.
                        let mut media = Vec::new();
                        if let (false, Some(store)) = (images.is_empty(), &self.artifacts) {
                            let (shown, lines) = mcp_images(images, store).await;
                            payload["images"] = json!(lines);
                            media = shown;
                        }
                        let mut obs = Observation::ok(&intent.id, payload);
                        if out.is_error {
                            obs.status = kernel::ObsStatus::Error;
                        }
                        obs.media = media;
                        obs
                    }
                    Err(e) => Observation::error(&intent.id, e.to_string()),
                };
            }
            let Some(tool) = self.tools.get(&intent.tool) else {
                return Observation::denial(&intent.id, format!("unknown tool '{}'", intent.tool));
            };
            run_tool(tool.as_ref(), intent).await
        };
        match &self.sandbox {
            Some(workspace) => kernel::egress::workspace_scope(workspace.root(), run).await,
            None => run.await,
        }
    }

    async fn mutation_preflight(&self, intent: &ToolIntent) -> Option<Observation> {
        let tool = self.tools.get(&intent.tool)?;
        match &self.sandbox {
            Some(workspace) => {
                kernel::egress::workspace_scope(
                    workspace.root(),
                    mutation_preflight(tool.as_ref(), intent),
                )
                .await
            }
            None => mutation_preflight(tool.as_ref(), intent).await,
        }
    }

    fn only_waits(&self, intent: &ToolIntent) -> bool {
        intent.tool == "task.output" && intent.args.get("task_id").is_some()
    }

    async fn apply_logged(&self, tool: &str, applied: &Value) -> Result<(), String> {
        let Some(store) = self
            .memory
            .as_ref()
            .filter(|_| self.tools.contains_key(tool))
        else {
            return Err(format!("no memory index for {tool}"));
        };
        let op: memory::MemoryOp =
            serde_json::from_value(applied.clone()).map_err(|error| error.to_string())?;
        store
            .apply_async(&op)
            .await
            .map_err(|error| error.to_string())
    }

    fn observation_delivered(&self, tool: &str, observation: &Observation) {
        if let Some(tool) = self.tools.get(tool) {
            tool.delivered(observation);
        }
    }

    fn changed_files(&self, tool: &str, observation: &Observation) -> bool {
        self.tools
            .get(tool)
            .is_some_and(|tool| tool.changed_files(observation))
    }

    fn failed(&self, tool: &str, observation: &Observation) -> bool {
        self.tools
            .get(tool)
            .map_or(observation.status == kernel::ObsStatus::Error, |tool| {
                tool.failed(observation)
            })
    }

    async fn preview(&self, intent: &ToolIntent) -> Option<String> {
        match self.tools.get(&intent.tool) {
            Some(t) => t.preview(&intent.args).await,
            None => None,
        }
    }

    fn command_line(&self, intent: &ToolIntent) -> Option<kernel::CommandLine> {
        self.tools.get(&intent.tool)?.command_line(&intent.args)
    }
}

/// Reading something in: a text file, an image, a stored artifact page, or
/// just a file's size. All read-only, all the same timeout — the difference is
/// only what is being addressed, and `path` and `hash` never appear together.
struct Read {
    text: FsRead,
    image: ImageView,
    artifact: ReadArtifact,
    count: WordCount,
    /// `render: true`; absent when no Chromium-family browser is installed.
    page: Option<browser::BrowserScreenshot>,
    images_reach_model: Arc<std::sync::atomic::AtomicBool>,
}

/// What `read` says of text to every model; images are added for those that see.
macro_rules! read_text {
    () => {
        "Read a file by `path`, a stored result included. Text comes a page at a time: \
         up to 2000 lines from `offset` (1-based), fewer with `limit`, each as `N|text`; \
         leave the number and bar out when you edit. When more remains, the result says how \
         to continue. `count: true` gives words, lines and characters. A path outside the \
         workspace asks permission."
    };
}

impl Read {
    fn sees_images(&self) -> bool {
        self.images_reach_model
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// An image kept without an extension, such as a stored result, told by its first bytes. Only a file the chat
    /// may already read is looked at, so this never asks for approval before the read itself does.
    async fn image_without_extension(&self, path: &str) -> bool {
        if std::path::Path::new(path).extension().is_some() {
            return false;
        }
        let Some(resolved) = self.text.sbx.resolve_if_permitted(path).await else {
            return false;
        };
        resolved.is_file() && media::has_image_header(&header(&resolved).await.0)
    }

    /// Why an image would be wasted on this model, when it would be.
    fn no_use_for_images(&self, instead: &str) -> Result<(), ToolError> {
        if self.sees_images() {
            return Ok(());
        }
        Err(ToolError::Failed(format!(
            "this model cannot read images, and no vision model is configured to describe \
             them, so no image was made. {instead}"
        )))
    }
}

#[async_trait]
impl Tool for Read {
    fn delivered(&self, observation: &Observation) {
        self.text.delivered(observation);
    }
    fn check_outbound(&self, args: &Value) -> Result<(), ToolError> {
        if browser::needs_network(args) {
            kernel::egress::peek("browser.navigate", &json!({"url":arg_str(args,"path")?}))
                .map_err(ToolError::Security)?;
        }
        Ok(())
    }
    fn name(&self) -> &str {
        "read"
    }
    /// A text page reads as numbered lines. Stored results, counts and images
    /// keep their own shape: none of them is a page of a file.
    fn model_view(&self, payload: &Value) -> Option<String> {
        self.text.model_view(payload)
    }
    // A model that images cannot reach is not told about them.
    fn description(&self) -> &str {
        if self.sees_images() {
            concat!(
                read_text!(),
                " An image path or stored image hash returns the picture itself, so use this \
                 rather than a shell command to look at a screenshot or diagram (large ones \
                 are scaled first). Pass \
                 `render: true` with an HTML file or http(s) URL to see the page as a \
                 screenshot; never launch a browser from the shell. A URL asks for network."
            )
        } else {
            read_text!()
        }
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Read
    }
    fn icon(&self) -> &'static str {
        "◇"
    }
    fn schema(&self) -> Value {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "File to read" },
                "offset": { "type": "integer", "minimum": 1, "description": "1-based first line" },
                "limit": { "type": "integer", "minimum": 1, "description": "How many lines to return" },
                "column": { "type": "integer", "minimum": 1, "description": "Start line `offset` at this byte" },
                "count": { "type": "boolean", "description": "Return word/line/character counts instead of contents" },
                "render": { "type": "boolean", "description": "Screenshot the page at `path` (HTML file or URL)" },
                "save_as": { "type": "string", "description": "With render: keep the screenshot as this .png file" }
            }
        });
        if !self.sees_images()
            && let Some(properties) = schema["properties"].as_object_mut()
        {
            properties.remove("render");
            properties.remove("save_as");
        }
        schema
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        // Not advertised: an older chat's note reads by hash, with offset and length in bytes, and still works.
        // A model that fills every field sends `"hash": ""` beside a path; a real hash still wins as before.
        let hash = args.get("hash");
        let real = hash
            .and_then(Value::as_str)
            .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()));
        if hash.is_some() && (real || !given(args, "path")) {
            return self.artifact.execute(args).await;
        }
        let path = arg_str(args, "path")
            .map_err(|_| ToolError::Args("read needs `path` or `hash`".into()))?;
        // An image is already a picture, so `render` on one just views it.
        let image = media::has_image_extension(std::path::Path::new(&path))
            || self.image_without_extension(&path).await;
        if args.get("render").and_then(Value::as_bool) == Some(true) && !image {
            self.no_use_for_images(
                "Check the page another way: read its source, or run a command that tests it.",
            )?;
            return match &self.page {
                Some(page) => page.render(args).await,
                None => Err(ToolError::Failed(
                    "no Chrome, Chromium, Edge or Brave was found to render the page; \
                     set MEDHA_BROWSER to a Chromium-family browser"
                        .into(),
                )),
            };
        }
        if args.get("count").and_then(Value::as_bool) == Some(true) {
            return self.count.execute(args).await;
        }
        // The extension only routes the call; `image.view` identifies the bytes
        // and reports a mislabelled file rather than guessing.
        if image {
            self.no_use_for_images(
                "Say what you need from the file, or inspect it with a command (its size, \
                 format or metadata).",
            )?;
            return self.image.execute(args).await;
        }
        let read = self.text.execute(args).await;
        // A stored result that is gone was cleaned up; saying so beats a bare "not found".
        let gone = std::path::Path::new(&path);
        if read.is_err() && !gone.exists() && self.artifact.store.hash_of(gone).is_some() {
            return Err(ToolError::Failed(format!(
                "{path} was a stored result that has been cleaned up: once the store passes its size \
                 limit, text results older than 30 days are removed. Run the command again to get \
                 its output."
            )));
        }
        read
    }
}

struct FsRead {
    sbx: Arc<WorkspaceSandbox>,
    shown: shown::ShownPages,
}

impl FsRead {
    /// The text of a Word, Excel, PowerPoint or PDF file, read through the sandbox like any file.
    async fn document_text(
        &self,
        path: &str,
        resolved: &std::path::Path,
        kind: documents::Kind,
    ) -> Result<String, ToolError> {
        let size = std::fs::metadata(resolved).map_or(0, |found| found.len());
        if size > documents::MAX_DOCUMENT_BYTES as u64 {
            return Err(ToolError::Failed(format!(
                "{path} is a {} of {}, over the 50 MB that read extracts; inspect it with a command",
                kind.label(),
                documents::human_size(size)
            )));
        }
        let bytes = self
            .sbx
            .read_bytes_resolved(resolved, documents::MAX_DOCUMENT_BYTES)
            .await
            .map_err(|error| ToolError::Failed(format!("read failed: {error}")))?;
        // A malformed file can make a parser panic; that is a failed read, not a crashed tool.
        tokio::task::spawn_blocking(move || documents::extract(kind, &bytes))
            .await
            .unwrap_or_else(|_| Err("its text could not be extracted".into()))
            .map_err(|reason| {
                ToolError::Failed(format!(
                    "{path} is a {}, but {reason}. Inspect or convert it with a command.",
                    kind.label()
                ))
            })
    }
}

/// One page of extracted text, shaped like a page read from a text file.
fn text_page(text: &str, start: u64, limit: u64) -> sandbox::LineRangeRead {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len() as u64;
    let first = start.saturating_sub(1).min(total);
    let last = first.saturating_add(limit).min(total);
    let mut content = lines[first as usize..last as usize].join("\n");
    if last > first {
        content.push('\n');
    }
    sandbox::LineRangeRead {
        content,
        start_line: first + 1,
        end_line: last,
        total_lines: Some(total),
        has_more: last < total,
        beyond_eof: total > 0 && start.saturating_sub(1) >= total,
        bytes_scanned: text.len() as u64,
    }
}

/// The first bytes of an already resolved file, and its size, enough to name its format.
async fn header(resolved: &std::path::Path) -> (Vec<u8>, u64) {
    let resolved = resolved.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut sample = Vec::new();
        let size = std::fs::metadata(&resolved).map_or(0, |found| found.len());
        if let Ok(file) = std::fs::File::open(&resolved) {
            let _ = file.take(32).read_to_end(&mut sample);
        }
        (sample, size)
    })
    .await
    .unwrap_or_default()
}

/// Names a binary file's type and size instead of a UTF-8 error the model cannot act on.
async fn binary_file(path: &str, resolved: &std::path::Path) -> ToolError {
    let (sample, size) = header(resolved).await;
    ToolError::Failed(format!(
        "{path} is a binary file ({}), not text, so read cannot show it. Inspect it with a \
         command (its format, size or metadata) or a tool made for that format.",
        documents::describe_binary(&sample, size)
    ))
}

/// Lets the model look at an image file itself, instead of the user having to
/// attach it. The pixels reach the model only if its route can carry them; the
/// kernel substitutes a description otherwise.
struct ImageView {
    sbx: Arc<WorkspaceSandbox>,
    artifacts: Arc<dyn kernel::ArtifactStore>,
}

#[async_trait]
impl Tool for ImageView {
    fn name(&self) -> &str {
        "read"
    }
    fn description(&self) -> &str {
        "Look at an image file: screenshots, diagrams, photos, rendered output. \
         Accepts PNG, JPEG, WebP, GIF, BMP, TIFF and ICO, and returns the picture \
         itself, not a text extract — use it instead of `read`, which only reads \
         text. Oversized images are scaled down and rotated photos are made upright \
         before you see them. An image already marked `[attached image: …]` in the \
         conversation is one you can see: do not call this for it, and do not go \
         looking for the path it came from — a dropped screenshot is usually a \
         temporary file that no longer exists."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn icon(&self) -> &'static str {
        "▣"
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace-relative or absolute path to the image" }
            },
            "required": ["path"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let path = arg_str(args, "path")?;
        let resolved = self.sbx.resolve(&path).await.map_err(|error| {
            if matches!(error, sandbox::SandboxError::WebAddress(_)) {
                return ToolError::Args(error.to_string());
            }
            // A screenshot dragged into the composer is already attached, and
            // its temporary file is usually gone by now. Say that instead of
            // reporting a path-resolution failure the model will try to debug.
            ToolError::Args(if std::path::Path::new(&path).exists() {
                format!("{path} is outside this workspace: {error}")
            } else {
                format!(
                    "{path} does not exist. If it was attached to the conversation you can \
                     already see it — look at the image rather than the path."
                )
            })
        })?;
        let image_path = resolved.clone();
        let artifacts = self.artifacts.clone();
        let image = tokio::task::spawn_blocking(move || {
            let raw = media::read_source(&image_path)?;
            media::for_history(raw)
        })
        .await
        .map_err(|error| ToolError::Failed(format!("image decode task failed: {error}")))?
        .map_err(|error| ToolError::Args(format!("{path}: {error}")))?;
        let (width, height, mime, note) = (image.width, image.height, image.mime, image.note);
        let byte_size = image.bytes.len();
        let hash = artifacts
            .put_async(image.bytes)
            .await
            .map_err(ToolError::Failed)?;
        let part = kernel::MediaPart {
            mime_type: mime.to_string(),
            source: kernel::MediaSource::Artifact(hash),
            label: resolved
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            width: Some(width),
            height: Some(height),
            byte_size: Some(byte_size),
            provider_state: Vec::new(),
        };
        Ok(json!({
            "path": resolved.display().to_string(),
            "width": width,
            "height": height,
            "mime": mime,
            "note": note,
            MEDIA: [serde_json::to_value(part).map_err(|e| ToolError::Failed(e.to_string()))?],
        }))
    }
}

/// One page of a read: at most this many lines, ending at a whole line before
/// [`page_limit`]. Larger files are read a page at a time.
const READ_PAGE_LINES: u64 = 2_000;

/// The most a page may hold so the model is shown it, not a stored copy of it: a share of the
/// result limit, leaving room for a note the kernel may add, and never too small to carry a page.
fn page_limit() -> usize {
    (kernel::result_limit() / 16 * 15).max(1_024)
}
/// Directory entries retained by one `fs.list` call; the count of what was
/// left out is still reported, so truncation is visible rather than silent.
const FS_LIST_MAX_ENTRIES: usize = 2_000;
const FS_READ_MAX_RANGE_SCAN_BYTES: u64 = 64 * 1024 * 1024;
/// The largest one file `grep` searches when it is named, the store's largest result.
const GREP_ONE_FILE_BYTES: u64 = 64 * 1024 * 1024;
const FS_READ_MAX_RANGE_OUTPUT_BYTES: usize = 2_000_000;

#[async_trait]
impl Tool for FsRead {
    fn delivered(&self, observation: &Observation) {
        self.shown.revisions.delivered(observation);
    }
    fn name(&self) -> &str {
        "read"
    }
    fn description(&self) -> &str {
        "Read a UTF-8 text file (workspace, or outside with permission), one page at \
         a time: up to 2000 lines from `offset` (1-based, default 1), or fewer with \
         `limit`. Lines come back as `N|text`; the number and bar are not part of the \
         file, so leave them out when you edit. When more remains, the result says \
         which offset continues it. Typical flow: `glob`/`grep` to find the line, \
         then read the range around it."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace-relative or absolute path" },
                "offset": { "type": "integer", "minimum": 1, "description": "1-based line to start at (optional; default 1)" },
                "limit": { "type": "integer", "minimum": 1, "description": "Max lines to return from offset (optional)" }
            },
            "required": ["path"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let path = arg_str(args, "path")?;
        let numeric_arg = |name: &str| -> Result<Option<u64>, ToolError> {
            match args.get(name) {
                None => Ok(None),
                Some(value) => value
                    .as_u64()
                    .filter(|value| *value > 0)
                    .map(Some)
                    .ok_or_else(|| ToolError::Args(format!("{name} must be a positive integer"))),
            }
        };
        let offset = numeric_arg("offset")?;
        let column = numeric_arg("column")?;
        let limit = if column.is_some() {
            Some(1)
        } else {
            numeric_arg("limit")?
        };
        // Resolve ONCE and reuse. Resolving is what prompts for a path outside
        // the workspace, so resolving per step asked the user to approve the
        // same file once per step — three dialogs for one whole-file read.
        let resolved = self
            .sbx
            .resolve(&path)
            .await
            .map_err(|e| ToolError::Failed(format!("read failed: {e}")))?;
        // A directory reaches the OS as "Is a directory (os error 21)", which
        // says nothing about what to do instead. Name the tools that answer the
        // question actually being asked.
        if resolved.is_dir() {
            return Err(ToolError::Args(format!(
                "{path} is a directory — use `ls` for its entries, `ls` with `depth` for a \
                 nested view, or `glob`/`grep` to find files inside it"
            )));
        }
        // Every read is a page: without a range it is the first one, so a large
        // file is read in steps rather than refused or sent whole.
        let start = offset.unwrap_or(1);
        let document = documents::Kind::of(&resolved);
        let mut range = match document {
            Some(kind) => {
                let text = self.document_text(&path, &resolved, kind).await?;
                text_page(&text, start, limit.unwrap_or(READ_PAGE_LINES))
            }
            None => match self
                .sbx
                .read_line_range_resolved(
                    &resolved,
                    start,
                    Some(limit.unwrap_or(READ_PAGE_LINES)),
                    FS_READ_MAX_RANGE_SCAN_BYTES,
                    FS_READ_MAX_RANGE_OUTPUT_BYTES,
                )
                .await
            {
                Ok(range) => range,
                Err(error) if error.to_string().contains("not valid UTF-8") => {
                    let bytes = self
                        .sbx
                        .read_bytes_resolved(&resolved, documents::MAX_DOCUMENT_BYTES)
                        .await
                        .ok();
                    match bytes.as_deref().and_then(documents::utf16) {
                        Some(text) => text_page(&text, start, limit.unwrap_or(READ_PAGE_LINES)),
                        None => return Err(binary_file(&path, &resolved).await),
                    }
                }
                Err(error) => return Err(ToolError::Failed(format!("read failed: {error}"))),
            },
        };
        let limit = page_limit();
        // Part of one long line. It is not remembered as read: it is not a whole line to edit against.
        if let Some(column) = column.filter(|_| !range.content.is_empty()) {
            let line = range.content.trim_end_matches(['\r', '\n']);
            let mut from = usize::try_from(column - 1)
                .unwrap_or(usize::MAX)
                .min(line.len());
            while !line.is_char_boundary(from) {
                from -= 1;
            }
            let mut to = from.saturating_add(limit).min(line.len());
            while !line.is_char_boundary(to) {
                to -= 1;
            }
            kernel::egress::file_read(&line[from..to]);
            return Ok(json!({
                "path": path,
                "resolved_path": resolved,
                "line": start,
                "column": from + 1,
                "part": &line[from..to],
                "line_bytes": line.len(),
                "next_column": (to < line.len()).then_some(to + 1),
            }));
        }
        // A page ends at the last whole line whose view, numbered, still fits; the next one
        // starts where it stopped. A single line too long for a page is cut, and still shown.
        let (mut shown, mut cut, mut lines) = (0, 0, 0u64);
        for line in range.content.split_inclusive('\n') {
            let number = (start + lines).to_string().len() + 1;
            if shown + number + line.len() > limit {
                break;
            }
            shown += number + line.len();
            cut += line.len();
            lines += 1;
        }
        if cut == 0 && !range.content.is_empty() {
            cut = limit.min(range.content.len());
            while !range.content.is_char_boundary(cut) {
                cut -= 1;
            }
            lines = 1;
        }
        if cut < range.content.len() {
            range.content.truncate(cut);
            range.end_line = start + lines - 1;
            range.has_more = true;
        }
        let note = range.beyond_eof.then(|| {
            format!(
                "offset {start} is past end of file ({} lines)",
                range.total_lines.unwrap_or(0)
            )
        });
        kernel::egress::file_read(&range.content);
        Ok(json!({
            "path": path,
            "resolved_path": resolved,
            "content": range.content,
            "start_line": range.start_line,
            "end_line": range.end_line,
            "total_lines": range.total_lines,
            "has_more": range.has_more,
            "bytes_scanned": range.bytes_scanned,
            "note": note,
            "extracted_from": document.map(documents::Kind::label),
        }))
    }

    /// The page as numbered lines, remembered as shown so that the same lines
    /// pasted back into a write or an edit are recognised.
    fn model_view(&self, payload: &Value) -> Option<String> {
        if payload.get("part").is_some() {
            return model_view::line_part(payload);
        }
        let view = model_view::file_page(payload)?;
        if let (Some(content), Some(start)) =
            (payload["content"].as_str(), payload["start_line"].as_u64())
        {
            let lines = model_view::page_lines(content)
                .map(|line| line.trim_end_matches('\r').to_owned())
                .collect();
            self.shown.remember(start, lines);
        }
        Some(view)
    }
}

/// Changing part of a file: one substring, or several substitutions atomically.
/// Whole-file writes belong to `write`.
struct Edit {
    replace: FsEdit,
    many: MultiEdit,
}

#[async_trait]
impl Tool for Edit {
    async fn mutation_preflight(&self, args: &Value) -> Result<(), ToolError> {
        let args = &*edit_args(args);
        if self.shape(args).is_none() {
            return Ok(());
        }
        for field in ["old_string", "new_string"] {
            for text in args.get(field).into_iter().chain(
                args["edits"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|edit| edit.get(field)),
            ) {
                if let Some(reason) = text
                    .as_str()
                    .and_then(|text| self.replace.shown.refusal(field, text))
                {
                    return Err(ToolError::Args(reason));
                }
            }
        }
        protected_writes::preflight(&self.replace.sbx, args, None).await
    }
    fn name(&self) -> &str {
        "edit"
    }
    fn model_view(&self, payload: &Value) -> Option<String> {
        model_view::file_change(payload)
    }
    fn description(&self) -> &str {
        "Change part of an existing file. Give `old_string` (text copied from the file) and \
         `new_string` (what replaces it) — it must match one place unless `replace_all` is \
         true. Give \
         `edits` to apply several substitutions to the same file atomically, in order, \
         each seeing the previous one's result: all of them land or none do, so after a \
         failure re-read, fix the mismatch and resend every edit. To create a file or replace a whole \
         file, use `write`. Returns a unified diff. Supports paths outside the workspace \
         with permission."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::ReversibleLocal
    }
    fn mutation_key(&self, args: &Value) -> Option<String> {
        let path = args.get("path").and_then(Value::as_str);
        Some(lanes::file(self.replace.sbx.root(), path))
    }
    fn icon(&self) -> &'static str {
        "✎"
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace-relative or absolute path" },
                "old_string": { "type": "string", "description": "Text to replace, copied from the file. Must match exactly one place unless replace_all is true; add nearby lines to make it unique. Differences in indentation, trailing spaces or quote style are tolerated, different content is not" },
                "new_string": { "type": "string", "description": "Text that replaces old_string; must differ from it. An empty string deletes old_string" },
                "replace_all": { "type": "boolean", "description": "Replace every match instead of requiring exactly one (default false)" },
                "edits": {
                    "type": "array",
                    "description": "Several old_string/new_string pairs applied in order to one file, each seeing the previous result; if any fails, none is applied",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_string": { "type": "string" },
                            "new_string": { "type": "string" },
                            "replace_all": { "type": "boolean" }
                        },
                        "required": ["old_string", "new_string"]
                    }
                }
            },
            "required": ["path"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let args = &*edit_args(args);
        // Text for a file never carries a read's line numbers, in any shape.
        const TEXTS: [&str; 2] = ["old_string", "new_string"];
        let single = TEXTS.into_iter().map(|field| (field, &args[field]));
        let several = args["edits"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|edit| TEXTS.into_iter().map(move |field| (field, &edit[field])));
        for (field, text) in single.chain(several) {
            if let Some(reason) = text
                .as_str()
                .and_then(|text| self.replace.shown.refusal(field, text))
            {
                return Err(ToolError::Args(reason));
            }
        }
        match self.shape(args) {
            Some(Shape::Many) => self.many.execute(args).await,
            Some(Shape::Replace) => self.replace.execute(args).await,
            None => Err(ToolError::Args(
                "edit takes exactly one of: `old_string`+`new_string` (replace a \
                 substring) or `edits` (several substitutions at once). To create or \
                 replace a whole file, use `write`."
                    .into(),
            )),
        }
    }

    /// Delegated, not defaulted: the approval card renders this diff, and a
    /// merged tool that forgot it would have the operator approving a write
    /// they cannot see.
    async fn preview(&self, args: &Value) -> Option<String> {
        let args = &*edit_args(args);
        match self.shape(args)? {
            Shape::Many => self.many.preview(args).await,
            Shape::Replace => self.replace.preview(args).await,
        }
    }
}

enum Shape {
    Replace,
    Many,
}

impl Edit {
    /// Which edit this call is, or `None` when the arguments name more than one
    /// shape or none at all — including a whole-file `content`, which is `write`'s.
    fn shape(&self, args: &Value) -> Option<Shape> {
        let (edits, content, old) = (
            given(args, "edits"),
            given(args, "content"),
            given(args, "old_string"),
        );
        let all = args.get("replace_all") == Some(&Value::Bool(true));
        // For one replacement an empty `new_string` is a deletion, so any text counts.
        if edits && !content && !old && !given(args, "new_string") && !all {
            Some(Shape::Many)
        } else if !edits && !content && old && args.get("new_string").is_some_and(Value::is_string)
        {
            Some(Shape::Replace)
        } else {
            None
        }
    }
}

struct FsWrite {
    sbx: Arc<WorkspaceSandbox>,
    pins: PreviewPins,
    lsp: LspHandle,
    artifacts: Arc<dyn kernel::ArtifactStore>,
    shown: shown::ShownPages,
}
#[async_trait]
impl Tool for FsWrite {
    async fn mutation_preflight(&self, args: &Value) -> Result<(), ToolError> {
        if let Some(reason) = args["content"]
            .as_str()
            .and_then(|text| self.shown.refusal("content", text))
        {
            return Err(ToolError::Args(reason));
        }
        protected_writes::preflight(&self.sbx, args, Some(&self.shown.revisions)).await
    }
    fn name(&self) -> &str {
        "write"
    }
    fn model_view(&self, payload: &Value) -> Option<String> {
        model_view::file_change(payload)
    }
    fn description(&self) -> &str {
        "Create a file, or replace a whole file, with `content` (UTF-8 text). Creates \
         parent directories, snapshots any prior version and returns a diff. To change \
         part of an existing file, use `edit` instead: a smaller diff to review. \
         Replacing a file needs its whole current content known to this chat: a full \
         read, or your own write or edit since; re-read it after a command changes it. \
         Supports paths outside the workspace with permission."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::ReversibleLocal
    }
    fn mutation_key(&self, args: &Value) -> Option<String> {
        let path = args.get("path").and_then(Value::as_str);
        Some(lanes::file(self.sbx.root(), path))
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace-relative or absolute path" },
                "content": { "type": "string", "description": "File contents" }
            },
            "required": ["path", "content"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let path = arg_str(args, "path")?;
        let content = arg_str(args, "content")?;
        if let Some(reason) = self.shown.refusal("content", &content) {
            return Err(ToolError::Args(reason));
        }
        // Resolve/authorise first, then serialize on the canonical physical
        // target. Keep that exact target pinned through the write.
        let guard = self
            .sbx
            .path_guard(&path)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let inspection = self
            .sbx
            .inspect_guarded(&guard)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        self.pins.check(args, &path, &inspection.state)?;
        // Capture the prior contents (empty for a new file) so surfaces can
        // render a proper diff. Existing non-UTF-8 data is never presented as
        // proof that the target was absent.
        let (old, unreadable) = match inspection.bytes.as_deref() {
            None => (String::new(), false),
            Some(bytes) => match std::str::from_utf8(bytes) {
                Ok(text) => (text.to_owned(), false),
                Err(_) => (String::new(), true),
            },
        };
        if secret_marks::written(&old, &content) {
            return Err(ToolError::Args(secret_marks::write_refused(&path)));
        }
        if old != content
            && !self
                .shown
                .revisions
                .permits(guard.resolved(), &inspection.state)
        {
            return Err(ToolError::Args(format!(
                "Read all current pages of {path} before replacing the whole file, or use an exact targeted edit. Internal previews do not count as a read, and neither does a page too long to show in full: read those again with a smaller `limit`."
            )));
        }
        protected_writes::check(&self.sbx, guard.resolved(), &path, &inspection, &content)?;
        let baseline = if unreadable {
            None
        } else {
            pre_edit_lsp(&self.lsp, &self.sbx, &path, &old).await
        };
        let snapshot = file_checks::commit(&self.sbx, &guard, &content, &inspection.state).await?;
        let mut out = json!({ "path": path, "written": true, "snapshot": snapshot, "old": old, "new": content });
        self.shown.revisions.written(guard.resolved(), &content);
        file_checks::annotate(&mut out, &path, &old, &content);
        outputs::attach(&mut out, &self.sbx, guard.resolved(), &content).await;
        if unreadable {
            out["note"] = json!(
                "prior file existed but was unreadable (non-UTF-8 or permission denied); diff shows it as empty"
            );
        }
        if let Some(report) = post_edit_lsp(
            &self.lsp,
            &self.sbx,
            &self.artifacts,
            &path,
            &content,
            baseline,
        )
        .await
        {
            out["lsp"] = report;
        }
        Ok(out)
    }

    /// A diff against the file's current state so the approval card shows exactly
    /// what will land, capped so a large file cannot flood the prompt.
    async fn preview(&self, args: &Value) -> Option<String> {
        let path = args.get("path")?.as_str()?;
        let content = args.get("content")?.as_str()?;
        // Diff against the file's current state: a brand-new file shows as all
        // additions; an overwrite shows the real before→after change. An existing
        // but unreadable file must NOT masquerade as "new file" — that hides a
        // destructive overwrite from the approval card.
        let inspection = self.sbx.inspect_if_permitted(path).await.ok().flatten();
        let (old, unreadable) = match inspection.as_ref().and_then(|value| value.bytes.as_deref()) {
            None if inspection
                .as_ref()
                .is_some_and(|value| value.state == sandbox::GuardedFileState::Missing) =>
            {
                (String::new(), false)
            }
            Some(bytes) => match std::str::from_utf8(bytes) {
                Ok(text) => (text.to_owned(), false),
                Err(_) => (String::new(), true),
            },
            None => (String::new(), true),
        };
        if let Some(inspection) = &inspection {
            self.pins.pin(args, &inspection.state);
        }
        let diff = cap_preview(&make_diff(path, &old, content));
        if unreadable {
            Some(format!(
                "⚠ OVERWRITES an existing file whose contents can't be read (non-UTF-8 or permission denied) — this is not a new file.\n{diff}"
            ))
        } else {
            Some(diff)
        }
    }
}

/// Read a file for diffing. Distinguishes "missing" (empty, false) from "exists
/// but unreadable" (empty, true) so a preview cannot call an overwrite a new file.
/// `may_prompt` is false for previews, which must not raise a permission dialog.
#[cfg(test)]
async fn read_or_flag_unreadable(
    sbx: &WorkspaceSandbox,
    path: &str,
    may_prompt: bool,
) -> (String, bool) {
    // Resolve once. Resolving is what prompts for an out-of-workspace path, so
    // resolving again on the error path asked the user a second time for the
    // very file that had just failed to read.
    let resolved = if may_prompt {
        sbx.resolve(path).await.ok()
    } else {
        sbx.resolve_if_permitted(path).await
    };
    let Some(resolved) = resolved else {
        // A preview that may not ask cannot tell whether a file is there, and
        // reporting a possible overwrite as a new file is the dangerous
        // direction to be wrong in — so it reports "unreadable" instead.
        return (String::new(), !may_prompt);
    };
    match sbx.read_resolved(&resolved).await {
        Ok(s) => (s, false),
        Err(_) => (String::new(), resolved.exists()),
    }
}

/// Listing a directory: one level by default, or a depth-limited tree. Same
/// blast radius, same timeout, same question — "what is in here".
struct Ls {
    flat: FsList,
    tree: Tree,
}

#[async_trait]
impl Tool for Ls {
    fn name(&self) -> &str {
        "ls"
    }
    fn description(&self) -> &str {
        "List what is in a directory. By default the immediate entries, with directories \
         suffixed '/'. Pass `depth` for an indented, gitignore-aware tree that skips \
         .git/target/node_modules — the fastest way to orient in an unfamiliar project. \
         Use `glob` to match files by pattern anywhere in the tree, `grep` to search \
         file contents. Supports paths outside the workspace with permission."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Search
    }
    fn icon(&self) -> &'static str {
        "▸"
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Directory to list (default '.')" },
                "depth": { "type": "integer", "minimum": 1, "description": "Levels deep; omit for one level" },
                "max_entries": { "type": "integer", "description": "Cap on entries in a tree (default 300)" }
            }
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        if given(args, "depth") {
            self.tree.execute(args).await
        } else {
            self.flat.execute(args).await
        }
    }
}

struct FsList {
    sbx: Arc<WorkspaceSandbox>,
}
#[async_trait]
impl Tool for FsList {
    fn name(&self) -> &str {
        "ls"
    }
    fn icon(&self) -> &'static str {
        "▸"
    }
    fn description(&self) -> &str {
        "List the immediate entries of a directory (directories suffixed with '/'). \
         For recursive discovery by name use `glob`; to search file contents use \
         `grep`. Supports paths outside workspace with permission."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "path": { "type": "string", "description": "Workspace-relative or absolute dir (default '.')" } }
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let listing = self
            .sbx
            .list_bounded(path, FS_LIST_MAX_ENTRIES)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let mut out = json!({ "path": path, "entries": listing.entries });
        if listing.total > FS_LIST_MAX_ENTRIES {
            out["truncated"] = json!(true);
            out["total_entries"] = json!(listing.total);
            out["note"] = json!(format!(
                "showing {FS_LIST_MAX_ENTRIES} of {} entries — use `glob` with a pattern to narrow",
                listing.total
            ));
        }
        Ok(out)
    }
}

/// Preview→execute revision pins. A revision includes SHA-256 content and file
/// identity, so create/delete, edits, and same-content replacement all
/// invalidate an approval. Keys are the complete serialized args rather than a
/// 64-bit hash, avoiding an approval-pin collision surface.
#[derive(Default)]
struct PreviewPins(std::sync::Mutex<std::collections::HashMap<String, sandbox::GuardedFileState>>);

impl PreviewPins {
    fn pin(&self, args: &Value, state: &sandbox::GuardedFileState) {
        let mut map = self.0.lock().unwrap();
        if map.len() > 64 {
            map.clear(); // bound stale pins from denied/abandoned previews
        }
        map.insert(args.to_string(), state.clone());
    }
    /// Take the pin for these args (if any) and verify the guarded revision.
    fn check(
        &self,
        args: &Value,
        path: &str,
        state: &sandbox::GuardedFileState,
    ) -> Result<(), ToolError> {
        let pinned = self.0.lock().unwrap().remove(&args.to_string());
        match pinned {
            Some(pinned) if pinned != *state => Err(ToolError::Failed(format!(
                "{path} changed after the approved preview; re-run the edit to preview the current content"
            ))),
            _ => Ok(()),
        }
    }
}

struct FsEdit {
    sbx: Arc<WorkspaceSandbox>,
    pins: PreviewPins,
    lsp: LspHandle,
    artifacts: Arc<dyn kernel::ArtifactStore>,
    shown: shown::ShownPages,
}
#[async_trait]
impl Tool for FsEdit {
    fn name(&self) -> &str {
        "edit"
    }
    fn model_view(&self, payload: &Value) -> Option<String> {
        model_view::file_change(payload)
    }
    fn description(&self) -> &str {
        "Edit a file by replacing an exact substring. `old_string` must match uniquely unless `replace_all` is true. Returns a unified diff. Supports paths outside workspace with permission."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::ReversibleLocal
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace-relative or absolute path" },
                "old_string": { "type": "string", "description": "Exact text to replace" },
                "new_string": { "type": "string", "description": "Replacement text" },
                "replace_all": { "type": "boolean", "description": "Replace every occurrence (default false)" }
            },
            "required": ["path", "old_string", "new_string"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let path = arg_str(args, "path")?;
        let old_s = arg_str(args, "old_string")?;
        let new_s = arg_str(args, "new_string")?;
        let replace_all = args
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        validate_edit(&old_s, &new_s)?;

        // Resolve/authorise first, then serialize on the canonical physical
        // target so raw aliases cannot read the same original concurrently.
        let guard = self
            .sbx
            .path_guard(&path)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let inspection = self
            .sbx
            .inspect_guarded(&guard)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let content = String::from_utf8(
            inspection
                .bytes
                .clone()
                .ok_or_else(|| ToolError::Failed(format!("{path} does not exist")))?,
        )
        .map_err(|_| ToolError::Failed(format!("{path} is not valid UTF-8")))?;
        self.pins.check(args, &path, &inspection.state)?;
        let done = edit_match::replace(&content, &old_s, &new_s, replace_all).map_err(|miss| {
            let help = match miss {
                edit_match::Miss::NotFound => {
                    let why =
                        self.shown
                            .revisions
                            .stale(guard.resolved(), &inspection.state, &content);
                    miss_help(&self.shown, edit_match::help(&content, &old_s), why)
                }
                edit_match::Miss::Ambiguous(_) | edit_match::Miss::Mark => String::new(),
            };
            ToolError::Failed(format!("{}{help}", missed(miss, &path)))
        })?;
        let note = edit_note(done.loose, done.note.as_slice());
        let updated = done.text;
        if updated == content {
            return Ok(
                json!({ "path": path, "replacements": 0, "old": content, "new": updated, "note": note }),
            );
        }
        protected_writes::check(&self.sbx, guard.resolved(), &path, &inspection, &updated)?;
        let baseline = pre_edit_lsp(&self.lsp, &self.sbx, &path, &content).await;
        let known = self
            .shown
            .revisions
            .permits(guard.resolved(), &inspection.state);
        let snapshot = file_checks::commit(&self.sbx, &guard, &updated, &inspection.state).await?;
        // The chat knew every byte before, so it knows every byte now; a blind edit earns no such credit.
        if known {
            self.shown.revisions.written(guard.resolved(), &updated);
        }
        let diff = make_diff(&path, &content, &updated);
        let mut out = json!({
            "path": path,
            "diff": diff,
            // Raw before/after content too, so a richer surface (e.g. a TUI)
            // can build its own view (side-by-side) instead of re-parsing the
            // pre-rendered unified diff string.
            "old": content,
            "new": updated,
            "replacements": done.count,
            "snapshot": snapshot
        });
        file_checks::annotate(&mut out, &path, &content, &updated);
        outputs::attach(&mut out, &self.sbx, guard.resolved(), &updated).await;
        if let Some(note) = note {
            out["note"] = json!(note);
        }
        if let Some(report) = post_edit_lsp(
            &self.lsp,
            &self.sbx,
            &self.artifacts,
            &path,
            &updated,
            baseline,
        )
        .await
        {
            out["lsp"] = report;
        }
        Ok(out)
    }

    /// Compute the diff without writing — the real preview for the gate. Mirrors
    /// `execute`'s match logic so the card reflects what will actually happen
    /// (including the "not found" / "ambiguous match" cases that would fail).
    async fn preview(&self, args: &Value) -> Option<String> {
        let path = args.get("path")?.as_str()?;
        let old_s = args.get("old_string")?.as_str()?;
        let new_s = args.get("new_string")?.as_str()?;
        let replace_all = args
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // Never prompts: a preview runs before the approval card, so asking to
        // authorise the path here would question the user before telling them
        // what it is for — and again when the edit actually runs.
        let inspection = self.sbx.inspect_if_permitted(path).await.ok()??;
        self.pins.pin(args, &inspection.state);
        let content = String::from_utf8(inspection.bytes.unwrap_or_default()).ok()?;
        match edit_match::replace(&content, old_s, new_s, replace_all) {
            Ok(done) => Some(cap_preview(&make_diff(path, &content, &done.text))),
            Err(miss) => Some(format!("({} — this edit would fail)", missed(miss, path))),
        }
    }
}

struct WordCount {
    sbx: Arc<WorkspaceSandbox>,
}

#[async_trait]
impl Tool for WordCount {
    fn name(&self) -> &str {
        "read"
    }
    fn icon(&self) -> &'static str {
        "#"
    }
    fn description(&self) -> &str {
        "Count words, lines, and characters in a workspace file. Supports paths outside workspace with permission."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace-relative or absolute path to the file" }
            },
            "required": ["path"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let path = arg_str(args, "path")?;
        // Resolve through the sandbox (this is what prompts for an
        // out-of-workspace path), then stream the counts: unlike a whole-file
        // read, a multi-gigabyte file costs one fixed buffer, which also keeps
        // this tool from bypassing the fs.read whole-file cap.
        let resolved = self
            .sbx
            .resolve(&path)
            .await
            .map_err(|e| ToolError::Failed(format!("read failed: {e}")))?;
        let counts = tokio::task::spawn_blocking(move || stream_text_counts(&resolved))
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?
            .map_err(|e| ToolError::Failed(format!("read failed: {e}")))?;
        Ok(json!({
            "path": path,
            "lines": counts.lines,
            "words": counts.words,
            "chars": counts.chars,
        }))
    }
}

struct TextCounts {
    lines: u64,
    words: u64,
    chars: u64,
}

/// Render a relative path as a portable, forward-slash string so directory
/// walks (grep, glob, tree) and skill bundles list identically on Windows and
/// Unix. Only relative paths pass through here; each component carries its
/// filename bytes verbatim, so a Unix name containing a backslash is preserved
/// rather than rewritten into a separator.
pub(crate) fn portable_rel(path: &std::path::Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Line/word/char counts computed in one 64 KiB-buffered pass. Semantics match
/// `str::lines` / `split_whitespace` / `chars` on the whole file; a UTF-8
/// sequence split across chunk boundaries is carried over, never miscounted.
fn stream_text_counts(path: &std::path::Path) -> Result<TextCounts, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut reader = std::io::BufReader::new(file);
    let mut buf = vec![0u8; 64 * 1024];
    let mut carry: Vec<u8> = Vec::with_capacity(8);
    let mut counts = TextCounts {
        lines: 0,
        words: 0,
        chars: 0,
    };
    let mut in_word = false;
    let mut last_was_newline = true;
    let mut any_content = false;
    loop {
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        carry.extend_from_slice(&buf[..n]);
        let valid_up_to = match std::str::from_utf8(&carry) {
            Ok(_) => carry.len(),
            Err(error) => {
                if error.error_len().is_some() {
                    return Err(format!("{} is not valid UTF-8", path.display()));
                }
                error.valid_up_to()
            }
        };
        // SAFETY: from_utf8 just confirmed `carry[..valid_up_to]` is valid UTF-8.
        let text = unsafe { std::str::from_utf8_unchecked(&carry[..valid_up_to]) };
        for ch in text.chars() {
            counts.chars += 1;
            any_content = true;
            if ch == '\n' {
                counts.lines += 1;
                last_was_newline = true;
            } else {
                last_was_newline = false;
            }
            if ch.is_whitespace() {
                in_word = false;
            } else if !in_word {
                in_word = true;
                counts.words += 1;
            }
        }
        carry.drain(..valid_up_to);
        if carry.len() >= 4 {
            return Err(format!("{} is not valid UTF-8", path.display()));
        }
    }
    if !carry.is_empty() {
        return Err(format!("{} is not valid UTF-8", path.display()));
    }
    // `str::lines` counts a trailing segment without a final newline.
    if any_content && !last_was_newline {
        counts.lines += 1;
    }
    Ok(counts)
}

struct Grep {
    sbx: Arc<WorkspaceSandbox>,
    store: Arc<dyn kernel::ArtifactStore>,
}
#[async_trait]
impl Tool for Grep {
    fn name(&self) -> &str {
        "grep"
    }
    fn model_view(&self, payload: &Value) -> Option<String> {
        model_view::grep(payload)
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Search
    }
    fn description(&self) -> &str {
        "Search files by regular expression, skipping ignored and hidden files, target/, \
         node_modules and binaries. A file named in `path`, a stored result included, is \
         searched whole."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Regular expression (Rust regex syntax)" },
                "path": { "type": "string", "description": "Folder or file" },
                "glob": { "type": "string", "description": "Only these files" },
                "output_mode": { "type": "string", "enum": ["content", "files", "count"] },
                "case_insensitive": { "type": "boolean" },
                "literal": { "type": "boolean" },
                "hidden": { "type": "boolean" },
                "context": { "type": "integer", "description": "Lines around each match" },
                "max_results": { "type": "integer" }
            },
            "required": ["pattern"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let pattern = arg_str(args, "pattern")?;
        let mode = args
            .get("output_mode")
            .and_then(Value::as_str)
            .unwrap_or("content")
            .to_owned();
        if !matches!(mode.as_str(), "content" | "files" | "count") {
            return Err(ToolError::Args(
                "output_mode must be content, files or count".into(),
            ));
        }
        let ci = args
            .get("case_insensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let context = args.get("context").and_then(Value::as_u64).unwrap_or(0) as usize;
        let max = args
            .get("max_results")
            .and_then(Value::as_u64)
            .unwrap_or(200) as usize;
        let rel_path = args.get("path").and_then(Value::as_str).unwrap_or(".");

        let flag = |name: &str| args.get(name).and_then(Value::as_bool).unwrap_or(false);
        let hidden = flag("hidden");
        let pattern = match flag("literal") {
            true => regex::escape(&pattern),
            false => pattern,
        };
        let re = RegexBuilder::new(&pattern)
            .case_insensitive(ci)
            .build()
            .map_err(|e| ToolError::Args(format!("bad regex: {e}")))?;
        if let Some(hash) = args
            .get("hash")
            .and_then(Value::as_str)
            .filter(|hash| !hash.is_empty())
        {
            let store = self.store.clone();
            let hash = hash.to_owned();
            return tokio::task::spawn_blocking(move || search_stored(&store, &hash, &re, max))
                .await
                .map_err(|e| ToolError::Failed(e.to_string()))?;
        }
        let only = args
            .get("glob")
            .and_then(Value::as_str)
            .map(|glob| {
                ignore::overrides::OverrideBuilder::new(self.sbx.root())
                    .add(glob)
                    .and_then(|builder| builder.build())
                    .map_err(|e| ToolError::Args(format!("bad glob: {e}")))
            })
            .transpose()?;
        let start = self
            .sbx
            .resolve(rel_path)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let root = self.sbx.root().to_path_buf();

        // gitignore-aware, parallel-capable walk (ripgrep's engine). Standard
        // filters skip .git, hidden files (incl .medha), and gitignored paths;
        // we additionally skip build dirs that may not be gitignored.
        // Full walk + reads are blocking work — off the async runtime.
        tokio::task::spawn_blocking(move || {
            std::fs::metadata(&start).map_err(|error| {
                ToolError::Failed(format!("cannot search {}: {error}", start.display()))
            })?;
            let mut matches: Vec<Value> = Vec::new();
            let mut truncated = false;
            let mut skipped_large = 0usize;
            let mut search_errors = Vec::new();
            let mut error_count = 0usize;
            // A file asked for by name is searched whole, a stored result included; a folder skips large files.
            let per_file = if start.is_file() {
                GREP_ONE_FILE_BYTES
            } else {
                1_000_000
            };
            let walk = WalkBuilder::new(&start)
                .standard_filters(true)
                .hidden(!hidden)
                .filter_entry(|e| !skip_dir(e))
                .build();

            'outer: for entry in walk {
                let dent = match entry {
                    Ok(dent) => dent,
                    Err(error) => {
                        error_count += 1;
                        if search_errors.len() < 10 {
                            search_errors.push(error.to_string());
                        }
                        continue;
                    }
                };
                if !dent.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    continue;
                }
                // Checked here, not given to the walk: an override there would also let ignored files through.
                if only
                    .as_ref()
                    .is_some_and(|only| !only.matched(dent.path(), false).is_whitelist())
                {
                    continue;
                }
                if dent.metadata().map(|m| m.len()).unwrap_or(0) > per_file {
                    skipped_large += 1;
                    continue;
                }
                let content = match std::fs::read_to_string(dent.path()) {
                    Ok(content) => content,
                    Err(error) if error.kind() == std::io::ErrorKind::InvalidData => continue,
                    Err(error) => {
                        error_count += 1;
                        if search_errors.len() < 10 {
                            search_errors.push(format!("{}: {error}", dent.path().display()));
                        }
                        continue;
                    }
                };
                let rel = portable_rel(dent.path().strip_prefix(&root).unwrap_or(dent.path()));
                let lines: Vec<&str> = content.lines().collect();
                if mode != "content" {
                    let found = lines.iter().filter(|line| re.is_match(line)).count();
                    if found > 0 {
                        if matches.len() >= max {
                            truncated = true;
                            break 'outer;
                        }
                        matches.push(match mode.as_str() {
                            "files" => json!(rel),
                            _ => json!({ "path": rel, "matches": found }),
                        });
                    }
                    continue;
                }
                for (i, line) in lines.iter().enumerate() {
                    if let Some(found) = re.find(line) {
                        if matches.len() >= max {
                            truncated = true;
                            break 'outer;
                        }
                        let mut m = json!({ "path": rel, "line": i + 1 });
                        add_match_text(&mut m, line, found.start());
                        if context > 0 {
                            let lo = i.saturating_sub(context);
                            let hi = i.saturating_add(context).saturating_add(1).min(lines.len());
                            let ctx: Vec<String> = (lo..hi)
                                .map(|j| format!("{}: {}", j + 1, clip_marked(lines[j], 200)))
                                .collect();
                            m["context"] = json!(ctx);
                        }
                        matches.push(m);
                    }
                }
            }
            let count = matches.len();
            let key = match mode.as_str() {
                "files" => "files",
                "count" => "counts",
                _ => "matches",
            };
            let mut out = json!({ key: matches, "count": count, "truncated": truncated });
            if error_count > 0 {
                out["incomplete"] = json!(true);
                out["error_count"] = json!(error_count);
                out["errors"] = json!(search_errors);
            }
            if skipped_large > 0 {
                out["note"] = json!(format!(
                    "[skipped {skipped_large} file(s) >1MB — not searched; use shell.exec grep for those]"
                ));
            }
            Ok(out)
        })
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))?
    }
}

/// A hit's text: the whole line, or for a long one the part around the match and the column it is at.
fn add_match_text(hit: &mut Value, line: &str, start: usize) {
    const WINDOW: usize = 200;
    if line.len() <= WINDOW {
        hit["text"] = json!(line);
        return;
    }
    let mut from = start.saturating_sub(WINDOW / 4);
    while !line.is_char_boundary(from) {
        from -= 1;
    }
    let mut to = (from + WINDOW).min(line.len());
    while !line.is_char_boundary(to) {
        to -= 1;
    }
    let before = if from > 0 { "… " } else { "" };
    let after = if to < line.len() { " …" } else { "" };
    hit["text"] = json!(format!("{before}{}{after}", &line[from..to]));
    hit["column"] = json!(start + 1);
}

/// Searches one stored result line by line; a hit's `offset` is the byte to `read` it from.
fn search_stored(
    store: &Arc<dyn kernel::ArtifactStore>,
    hash: &str,
    re: &regex::Regex,
    max: usize,
) -> Result<Value, ToolError> {
    const MAX_SEARCHED: usize = GREP_ONE_FILE_BYTES as usize;
    let failed = |error: String| {
        ToolError::Failed(format!(
            "no result stored under hash {hash} ({error}); use a hash a tool result printed"
        ))
    };
    let size = store.size(hash).map_err(failed)?;
    if size > MAX_SEARCHED {
        return Err(ToolError::Failed(format!(
            "this stored result is {size} bytes, too large to search; read it by offset"
        )));
    }
    let mut bytes = Vec::with_capacity(size);
    while bytes.len() < size {
        let part = store.get(hash, bytes.len(), None).map_err(failed)?;
        if part.is_empty() {
            break;
        }
        bytes.extend_from_slice(&part);
    }
    let text = String::from_utf8_lossy(&bytes);
    let (mut matches, mut truncated, mut offset) = (Vec::new(), false, 0);
    for (index, raw) in text.split_inclusive('\n').enumerate() {
        let line = raw.trim_end_matches(['\r', '\n']);
        if let Some(found) = re.find(line) {
            if matches.len() >= max {
                truncated = true;
                break;
            }
            let mut hit = json!({ "line": index + 1, "offset": offset });
            add_match_text(&mut hit, line, found.start());
            matches.push(hit);
        }
        offset += raw.len();
    }
    let count = matches.len();
    Ok(json!({ "hash": hash, "matches": matches, "count": count, "truncated": truncated }))
}

/// Clip a line to `max` chars with an explicit marker (never silently truncate).
fn clip_marked(line: &str, max: usize) -> String {
    if line.chars().count() <= max {
        return line.to_string();
    }
    let mut s: String = line.chars().take(max).collect();
    s.push_str(" …[line truncated]");
    s
}

/// Skip build dirs that may not be gitignored, and `.git`/`.medha` even when hidden files are searched.
fn skip_dir(e: &ignore::DirEntry) -> bool {
    sandbox::is_protected(e.path())
        || (e.file_type().map(|t| t.is_dir()).unwrap_or(false)
            && matches!(
                e.file_name().to_str(),
                Some("target" | "node_modules" | ".git" | ".medha")
            ))
}

struct Glob {
    sbx: Arc<WorkspaceSandbox>,
}
#[async_trait]
impl Tool for Glob {
    fn name(&self) -> &str {
        "glob"
    }
    fn icon(&self) -> &'static str {
        "✦"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Search
    }
    fn description(&self) -> &str {
        "Find files by name pattern across the whole workspace (recursive, \
         gitignore-aware), e.g. '**/*.rs' or 'src/**/test_*.py'. Faster and more \
         reliable than `find` via shell.exec for locating files by name; use \
         `grep` instead when searching by file *content*."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Glob pattern, e.g. '**/*.rs'" },
                "max_results": { "type": "integer", "description": "Cap on matches (default 500)" }
            },
            "required": ["pattern"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let pattern = arg_str(args, "pattern")?;
        let max = args
            .get("max_results")
            .and_then(Value::as_u64)
            .unwrap_or(500) as usize;
        let matcher = glob::Pattern::new(&pattern).map_err(|e| ToolError::Args(e.to_string()))?;
        let root = self.sbx.root().to_path_buf();

        // Full workspace walk is blocking work — off the async runtime.
        tokio::task::spawn_blocking(move || {
            let mut matches: Vec<String> = Vec::new();
            let mut truncated = false;
            let walk = WalkBuilder::new(&root).standard_filters(true).filter_entry(|e| !skip_dir(e)).build();
            for dent in walk.flatten() {
                if !dent.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    continue;
                }
                let rel = portable_rel(dent.path().strip_prefix(&root).unwrap_or(dent.path()));
                // `require_literal_separator` so `*` and `?` do NOT cross `/`:
                // `*.rs` matches `main.rs` but not `src/main.rs`, and `src/*.rs`
                // doesn't reach `src/a/b.rs`. Use `**` to span directories. Without
                // this, plain `*` spans path separators and over-matches wildly.
                if matcher.matches_with(&rel, glob::MatchOptions {
                    require_literal_separator: true,
                    ..Default::default()
                }) {
                    if matches.len() >= max {
                        truncated = true;
                        break;
                    }
                    matches.push(rel);
                }
            }
            matches.sort();
            let count = matches.len();
            Ok(json!({ "pattern": pattern, "matches": matches, "count": count, "truncated": truncated }))
        })
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))?
    }
}

struct CodeOutline {
    sbx: Arc<WorkspaceSandbox>,
    /// Answers from the language server when one can serve the file. The regex
    /// rules below only recognise declarations they have a pattern for, and only
    /// where the formatting matches; a server knows the file's real structure.
    lsp: LspHandle,
}

/// Map an LSP symbol kind number to a readable label. The numbers are fixed by
/// the protocol, so this is a lookup rather than a heuristic.
fn symbol_kind_label(kind: u8) -> &'static str {
    match kind {
        1 => "file",
        2 => "module",
        3 => "namespace",
        4 => "package",
        5 => "class",
        6 => "method",
        7 => "property",
        8 => "field",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "fn",
        13 => "var",
        14 => "const",
        23 => "struct",
        26 => "type",
        _ => "symbol",
    }
}

/// Text fallback. Language-aware, line-based symbol patterns. Each rule has a `kind` label and a
/// regex with a named `name` capture. Deliberately heuristic (no full parse): a
/// fast, dependency-light table of contents, not a compiler front-end.
fn outline_rules(path: &str) -> Vec<(&'static str, Regex)> {
    let ext = path.rsplit('.').next().unwrap_or("").to_lowercase();
    let r = |p: &str| Regex::new(p).unwrap();
    match ext.as_str() {
        "rs" => vec![
            (
                "fn",
                r(
                    r"^\s*(?:pub\s+)?(?:pub\([^)]*\)\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?(?:extern\s+\S+\s+)?fn\s+(?P<name>\w+)",
                ),
            ),
            (
                "struct",
                r(r"^\s*(?:pub\s+)?(?:pub\([^)]*\)\s+)?struct\s+(?P<name>\w+)"),
            ),
            ("enum", r(r"^\s*(?:pub\s+)?enum\s+(?P<name>\w+)")),
            (
                "trait",
                r(r"^\s*(?:pub\s+)?(?:unsafe\s+)?trait\s+(?P<name>\w+)"),
            ),
            ("impl", r(r"^\s*impl(?:<[^>]*>)?\s+(?P<name>[\w:]+)")),
            ("mod", r(r"^\s*(?:pub\s+)?mod\s+(?P<name>\w+)")),
            ("type", r(r"^\s*(?:pub\s+)?type\s+(?P<name>\w+)")),
            ("macro", r(r"^\s*macro_rules!\s*(?P<name>\w+)")),
        ],
        "py" => vec![
            ("class", r(r"^\s*class\s+(?P<name>\w+)")),
            ("def", r(r"^\s*(?:async\s+)?def\s+(?P<name>\w+)")),
        ],
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" => vec![
            (
                "class",
                r(r"^\s*(?:export\s+)?(?:default\s+)?(?:abstract\s+)?class\s+(?P<name>\w+)"),
            ),
            (
                "function",
                r(r"^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?function\*?\s+(?P<name>\w+)"),
            ),
            (
                "const",
                r(
                    r"^\s*(?:export\s+)?(?:const|let|var)\s+(?P<name>\w+)\s*=\s*(?:async\s+)?(?:function\b|\([^)]*\)\s*=>|\w+\s*=>)",
                ),
            ),
            (
                "interface",
                r(r"^\s*(?:export\s+)?interface\s+(?P<name>\w+)"),
            ),
            ("type", r(r"^\s*(?:export\s+)?type\s+(?P<name>\w+)")),
            (
                "enum",
                r(r"^\s*(?:export\s+)?(?:const\s+)?enum\s+(?P<name>\w+)"),
            ),
        ],
        "go" => vec![
            ("func", r(r"^\s*func\s+(?:\([^)]*\)\s*)?(?P<name>\w+)")),
            (
                "type",
                r(r"^\s*type\s+(?P<name>\w+)\s+(?:struct|interface)"),
            ),
        ],
        "rb" => vec![
            ("class", r(r"^\s*class\s+(?P<name>\w+)")),
            ("module", r(r"^\s*module\s+(?P<name>\w+)")),
            ("def", r(r"^\s*def\s+(?P<name>[\w.?!]+)")),
        ],
        "java" | "kt" | "scala" => vec![
            (
                "type",
                r(
                    r"^\s*(?:public|private|protected|abstract|final|static|sealed|open|data|\s)*\s*(?:class|interface|enum|object)\s+(?P<name>\w+)",
                ),
            ),
            (
                "method",
                r(
                    r"^\s*(?:public|private|protected|static|final|abstract|synchronized|override|fun|def|\s)+[\w<>\[\],.\s]+?\s+(?P<name>\w+)\s*\([^;{]*\)\s*\{?\s*$",
                ),
            ),
        ],
        "c" | "cc" | "cpp" | "cxx" | "h" | "hpp" => vec![
            ("type", r(r"^\s*(?:class|struct)\s+(?P<name>\w+)")),
            (
                "fn",
                r(r"^\s*(?:[\w:<>\*&]+\s+)+(?P<name>\w+)\s*\([^;]*\)\s*\{?\s*$"),
            ),
        ],
        _ => vec![],
    }
}

#[async_trait]
impl Tool for CodeOutline {
    fn name(&self) -> &str {
        "code"
    }
    fn icon(&self) -> &'static str {
        "⌗"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Search
    }
    fn description(&self) -> &str {
        "Extract a symbol map — functions, classes, structs, traits, methods, etc., \
         each with its line number — from a source file. A fast table of contents so \
         you can jump straight to a symbol with `read` (offset/limit) instead of \
         reading the whole file. When a language server can serve the file you get the \
         file's real structure and `backend` names the server; otherwise it falls back \
         to line-based patterns (Rust, Python, JS/TS, Go, Ruby, Java/Kotlin, C/C++) and \
         `backend` says \"text\"."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "path": { "type": "string", "description": "Workspace-relative or absolute path to a source file" } },
            "required": ["path"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let path = arg_str(args, "path")?;
        // Prefer the server: the regex rules below only find declarations they
        // have a pattern for, formatted the way the pattern expects. A server
        // reports the file's actual structure, including what the rules miss.
        if let Some(manager) = self.lsp.lock().ok().and_then(|slot| slot.clone())
            && let Ok(absolute) = self.sbx.resolve(&path).await
            && let lsp::QueryReport::Ready { server, items, .. } =
                manager.document_symbols(absolute).await
            && !items.is_empty()
        {
            let symbols: Vec<Value> = items
                .iter()
                .map(|symbol| {
                    json!({
                        "kind": symbol_kind_label(symbol.kind),
                        "name": symbol.name,
                        "line": symbol.location.range.start.line + 1,
                    })
                })
                .collect();
            return Ok(json!({
                "path": path,
                "backend": server,
                "symbols": symbols,
                "count": symbols.len(),
            }));
        }
        let content = self
            .sbx
            .read(&path)
            .await
            .map_err(|e| ToolError::Failed(format!("read failed: {e}")))?;
        let rules = outline_rules(&path);
        if rules.is_empty() {
            return Ok(
                json!({ "path": path, "symbols": [], "count": 0, "note": "unsupported file type for outline" }),
            );
        }
        let mut symbols: Vec<Value> = Vec::new();
        for (i, line) in content.lines().enumerate() {
            for (kind, re) in &rules {
                if let Some(caps) = re.captures(line)
                    && let Some(name) = caps.name("name")
                {
                    symbols.push(json!({ "kind": kind, "name": name.as_str(), "line": i + 1 }));
                    break; // one symbol per line
                }
            }
        }
        let count = symbols.len();
        Ok(json!({ "path": path, "backend": "text", "symbols": symbols, "count": count }))
    }
}

struct References {
    sbx: Arc<WorkspaceSandbox>,
    /// Answers from the language server when one can serve this file. The text
    /// scan still runs first — it is what turns a bare symbol name into the
    /// position the server needs — but its matches are a fallback, not the
    /// answer, whenever the server can do better.
    lsp: LspHandle,
}

/// Upgrade a text hit to compiler-resolved references.
///
/// A language server needs a position, and the caller only has a name; the text
/// scan bridges that. Any occurrence works as the anchor — the server resolves
/// whatever symbol is at that position — so the first hit is enough.
async fn lsp_upgrade(
    manager: &lsp::LspManager,
    hits: &[Value],
    symbol: &str,
    max: usize,
) -> Option<Value> {
    let first = hits.first()?;
    let path = first.get("path")?.as_str()?;
    let line = first.get("line")?.as_u64()? as u32;
    // Recorded during the scan against the raw line: the column has to land
    // inside the identifier or the server resolves nothing.
    let character = first.get("col")?.as_u64()? as u32;
    let report = manager
        .references(
            path,
            lsp::Position {
                line: line.saturating_sub(1),
                character,
            },
            true,
        )
        .await;
    let lsp::QueryReport::Ready { server, items, .. } = report else {
        return None;
    };
    // An empty result is not an upgrade: the anchor may have been a comment or
    // a string, and reporting "0 references" would be worse than the text hits.
    if items.is_empty() {
        return None;
    }
    let references: Vec<Value> = items
        .iter()
        .take(max)
        .map(|location| {
            json!({
                "path": location.path,
                "line": location.range.start.line + 1,
            })
        })
        .collect();
    Some(json!({
        "symbol": symbol,
        "backend": server,
        "references": references,
        "count": items.len(),
        "truncated": items.len() > max,
    }))
}

#[async_trait]
impl Tool for References {
    fn name(&self) -> &str {
        "code"
    }
    fn icon(&self) -> &'static str {
        "↗"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Search
    }
    fn description(&self) -> &str {
        "Find every place a symbol (function/type/variable name) is used. Give it a name; \
         it works out the rest. When a language server can serve the file you get \
         compiler-resolved references — the actual symbol, not same-named ones elsewhere \
         or mentions in comments — and `backend` names the server. Otherwise it falls back to a \
         whole-word text scan ('run' won't match 'running') and `backend` says \"text\". \
         This is the tool for 'where is X used' and for finding call sites before you \
         change or rename something. Use `grep` for free-form regex or non-code text."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "symbol": { "type": "string", "description": "Identifier to locate (matched as a whole word)" },
                "path": { "type": "string", "description": "Workspace-relative dir to scope the search (default '.')" },
                "max_results": { "type": "integer", "description": "Cap on references returned (default 200)" }
            },
            "required": ["symbol"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let symbol = arg_str(args, "symbol")?;
        let rel_path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let max = args
            .get("max_results")
            .and_then(Value::as_u64)
            .unwrap_or(200) as usize;

        // Deterministic whole-word match — the reason to use this over `grep`. We do
        // NOT classify definition-vs-use here: the caller sees the line text and can
        // judge that far more reliably than a language-specific keyword heuristic could.
        let esc = regex::escape(&symbol);
        let word = Regex::new(&format!(r"\b{esc}\b"))
            .map_err(|e| ToolError::Args(format!("bad symbol: {e}")))?;

        let start = self
            .sbx
            .resolve(rel_path)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let root = self.sbx.root().to_path_buf();
        let symbol_for_lsp = symbol.clone();

        // Full walk + reads are blocking work — off the async runtime.
        let scan = tokio::task::spawn_blocking(move || {
            let mut refs: Vec<Value> = Vec::new();
            let mut files = std::collections::HashSet::new();
            let mut truncated = false;
            let mut skipped_large = 0usize;
            let walk = WalkBuilder::new(&start).standard_filters(true).filter_entry(|e| !skip_dir(e)).build();
            'outer: for dent in walk.flatten() {
                if !dent.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    continue;
                }
                if dent.metadata().map(|m| m.len()).unwrap_or(0) > 1_000_000 {
                    skipped_large += 1;
                    continue;
                }
                let Ok(content) = std::fs::read_to_string(dent.path()) else { continue };
                let rel = portable_rel(dent.path().strip_prefix(&root).unwrap_or(dent.path()));
                for (i, line) in content.lines().enumerate() {
                    if let Some(found) = word.find(line) {
                        if refs.len() >= max {
                            truncated = true;
                            break 'outer;
                        }
                        files.insert(rel.clone());
                        refs.push(json!({
                            "path": rel,
                            "line": i + 1,
                            // The language server wants a 0-based UTF-16 offset
                            // into the raw line. Deriving it later from the
                            // trimmed, clipped `text` would be short by the
                            // indent and wrong again on any non-ASCII line.
                            "col": line[..found.start()].encode_utf16().count(),
                            "text": clip_marked(line.trim(), 200),
                        }));
                    }
                }
            }
            let count = refs.len();
            let file_count = files.len();
            let mut out = json!({ "symbol": symbol, "backend": "text", "references": refs, "count": count, "files": file_count, "truncated": truncated });
            if skipped_large > 0 {
                out["note"] = json!(format!(
                    "[skipped {skipped_large} file(s) >1MB — not searched; use shell.exec grep for those]"
                ));
            }
            Ok(out)
        })
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))?;

        let text_hits = scan?;
        // Prefer the server's answer. Text matching cannot tell this symbol from
        // an unrelated one of the same name, or from a mention in a comment; a
        // language server resolves the actual symbol. The caller asks the same
        // question either way and `backend` says which answered.
        let manager = self.lsp.lock().ok().and_then(|slot| slot.clone());
        if let Some(manager) = manager
            && let Some(hits) = text_hits.get("references").and_then(Value::as_array)
            && let Some(upgraded) = lsp_upgrade(&manager, hits, &symbol_for_lsp, max).await
        {
            return Ok(upgraded);
        }
        Ok(text_hits)
    }
}

/// Asking the code about itself: what a file declares, and where a symbol is
/// used. Both answer from a language server when one can serve the file and
/// fall back to a text scan otherwise, so they share one name and differ only
/// in what is addressed — a `path` or a `symbol`.
struct Code {
    outline: CodeOutline,
    references: References,
}

impl Code {
    fn new(sbx: Arc<WorkspaceSandbox>, lsp: LspHandle) -> Self {
        Self {
            outline: CodeOutline {
                sbx: Arc::clone(&sbx),
                lsp: Arc::clone(&lsp),
            },
            references: References { sbx, lsp },
        }
    }
}

#[async_trait]
impl Tool for Code {
    fn name(&self) -> &str {
        "code"
    }
    fn icon(&self) -> &'static str {
        "⌗"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Search
    }
    fn description(&self) -> &str {
        "Ask the code about itself. Both forms use a language server when one can \
         serve the file — so you get the real structure, not a pattern guess — and \
         `backend` names it, or says \"text\" when it fell back to a scan.\n\
         \n\
         `symbol` — every place that symbol is used, compiler-resolved: the actual \
         symbol, not same-named ones elsewhere or mentions in comments. This is the \
         tool for 'where is X used' and for finding call sites before renaming \
         something. Scope it with `path`. Use `grep` for free-form regex or prose.\n\
         `path` alone — that file's symbol map (functions, classes, structs, traits, \
         methods), each with its line, so you can jump straight to one with `read` \
         (offset/limit) instead of reading the whole file."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "symbol": { "type": "string", "description": "Identifier to locate (matched as a whole word)" },
                "path": { "type": "string", "description": "With `symbol`: directory to scope the search (default '.'). Alone: the source file to outline." },
                "max_results": { "type": "integer", "description": "With `symbol`: cap on references returned (default 200)" }
            }
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        match given(args, "symbol") {
            true => self.references.execute(args).await,
            false => self.outline.execute(args).await,
        }
    }
}

struct Tree {
    sbx: Arc<WorkspaceSandbox>,
}

#[async_trait]
impl Tool for Tree {
    fn name(&self) -> &str {
        "tree"
    }
    fn icon(&self) -> &'static str {
        "├"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Search
    }
    fn description(&self) -> &str {
        "Show a directory as an indented, depth-limited tree (gitignore-aware, skips \
         .git/target/node_modules) — the fastest way to orient in an unfamiliar \
         project. Use `glob` to match files by pattern, `ls` for one directory."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace-relative dir to root the tree (default '.')" },
                "depth": { "type": "integer", "description": "Max levels deep (default 2)" },
                "max_entries": { "type": "integer", "description": "Cap on entries listed (default 300)" }
            }
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let rel_path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let depth = args
            .get("depth")
            .and_then(Value::as_u64)
            .unwrap_or(2)
            .max(1) as usize;
        let max = args
            .get("max_entries")
            .and_then(Value::as_u64)
            .unwrap_or(300) as usize;
        let start = self
            .sbx
            .resolve(rel_path)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let rel_path = rel_path.to_string();

        // Directory walk is blocking work — off the async runtime.
        tokio::task::spawn_blocking(move || {
            let mut out = String::new();
            let mut count = 0usize;
            let mut truncated = false;
            let walk = WalkBuilder::new(&start)
                .max_depth(Some(depth))
                .standard_filters(true)
                .filter_entry(|e| !skip_dir(e))
                .sort_by_file_name(std::cmp::Ord::cmp)
                .build();
            for dent in walk.flatten() {
                let d = dent.depth();
                if d == 0 {
                    continue; // skip the root itself
                }
                if count >= max {
                    truncated = true;
                    break;
                }
                let is_dir = dent.file_type().map(|t| t.is_dir()).unwrap_or(false);
                let name = dent.file_name().to_string_lossy();
                out.push_str(&"  ".repeat(d - 1));
                out.push_str(&name);
                if is_dir {
                    out.push('/');
                }
                out.push('\n');
                count += 1;
            }
            if truncated {
                out.push_str(&format!(
                    "[truncated: first {max} entries shown — raise max_entries or narrow path]\n"
                ));
            }
            Ok(json!({ "path": rel_path, "tree": out, "entries": count, "truncated": truncated }))
        })
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))?
    }
}

/// Decode the longest valid UTF-8 prefix of `slice`, returning it with the
/// number of bytes it consumed so a caller can resume exactly where it ended.
fn decode_utf8_prefix(slice: &[u8]) -> (String, usize) {
    match std::str::from_utf8(slice) {
        Ok(s) => (s.to_string(), slice.len()),
        Err(e) if e.error_len().is_none() && e.valid_up_to() > 0 => {
            let v = e.valid_up_to();
            (String::from_utf8_lossy(&slice[..v]).into_owned(), v)
        }
        Err(_) => (String::from_utf8_lossy(slice).into_owned(), slice.len()),
    }
}

/// Round `at` down to a UTF-8 character boundary within `bytes`.
fn floor_utf8_boundary(bytes: &[u8], at: usize) -> usize {
    let mut at = at.min(bytes.len());
    while at > 0 && at < bytes.len() && (bytes[at] & 0xC0) == 0x80 {
        at -= 1;
    }
    at
}

struct ReadArtifact {
    store: Arc<dyn kernel::ArtifactStore>,
}
#[async_trait]
impl Tool for ReadArtifact {
    fn name(&self) -> &str {
        "read"
    }
    fn icon(&self) -> &'static str {
        "⎘"
    }
    fn description(&self) -> &str {
        "Continue reading a large output that was spilled to the artifact store — \
         whenever a tool result shows a hash and says only the first N chars are \
         shown, use this to read the rest. Page through with `offset`/`length` \
         until you have what you need. Never tell the user an output was truncated \
         or that you can't see it: the full content is here, so fetch it. \
         A stored image hash returns pixels again when read from offset 0 with no length."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "hash": { "type": "string", "description": "Artifact content hash" },
                "offset": { "type": "integer", "description": "Start byte (default 0)" },
                "length": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Bytes to read, at most one page. Defaults to a full \
                                    page; omit it and follow `next_offset`."
                }
            },
            "required": ["hash"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let hash = arg_str(args, "hash")?;
        let offset = args
            .get("offset")
            .and_then(Value::as_u64)
            .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
            .unwrap_or(0);
        // One page at most, which also bounds what is read into memory for it.
        let limit = page_limit();
        let length = args
            .get("length")
            .and_then(Value::as_u64)
            .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
            .unwrap_or(limit)
            .min(limit);
        // Name the actual failure. A raw `No such file` from the store reads as a
        // transient IO fault, so a model that guessed a hash guesses again rather
        // than changing approach — the observed failure mode is several invented
        // hashes in a row. Say that the hash is the problem, and where real ones
        // come from.
        let total = Arc::clone(&self.store)
            .size_async(hash.clone())
            .await
            .map_err(|err| {
                ToolError::Failed(format!(
                    "no artifact stored under hash {hash} ({err}). Artifact hashes are only \
                     valid if a tool result printed one — they cannot be guessed or \
                     constructed. A result older than 30 days may have been cleaned up; run \
                     its command again. To read a file from disk use `read`; to search it use \
                     `grep`."
                ))
            })?;
        let bytes = Arc::clone(&self.store)
            .get_async(hash.clone(), offset, Some(length))
            .await
            .map_err(ToolError::Failed)?;
        if offset == 0 && args.get("length").is_none() && media::has_image_header(&bytes) {
            if total > media::MAX_SOURCE_BYTES {
                return Err(ToolError::Args(
                    "stored image exceeds the 64 MiB source limit".into(),
                ));
            }
            let raw = Arc::clone(&self.store)
                .get_async(hash.clone(), 0, Some(media::MAX_SOURCE_BYTES + 1))
                .await
                .map_err(ToolError::Failed)?;
            let image = tokio::task::spawn_blocking(move || media::for_history(raw))
                .await
                .map_err(|error| ToolError::Failed(format!("image decode task failed: {error}")))?
                .map_err(|error| ToolError::Args(error.to_string()))?;
            let byte_size = image.bytes.len();
            let stored = Arc::clone(&self.store)
                .put_async(image.bytes)
                .await
                .map_err(ToolError::Failed)?;
            let part = kernel::MediaPart {
                mime_type: image.mime.to_owned(),
                source: kernel::MediaSource::Artifact(stored),
                label: Some(format!("stored image {hash}")),
                width: Some(image.width),
                height: Some(image.height),
                byte_size: Some(byte_size),
                provider_state: Vec::new(),
            };
            return Ok(
                json!({"hash":hash,"width":image.width,"height":image.height,"mime":image.mime,
                "note":image.note, MEDIA:[part]}),
            );
        }
        let lead = if offset > 0 {
            bytes.iter().take_while(|b| (**b & 0xC0) == 0x80).count()
        } else {
            0
        };
        let slice = &bytes[lead.min(bytes.len())..];
        // Fit the encoded payload under what one result may show. Shrinking on
        // the measured length rather than a guessed escape ratio keeps the
        // invariant exact for any content, including artifacts that escape
        // badly; `consumed` always shrinks, so this terminates.
        let mut take = slice.len();
        loop {
            let (content, consumed) = decode_utf8_prefix(&slice[..take]);
            let next_offset = offset + lead + consumed;
            let mut out = json!({
                "hash": hash,
                "offset": offset,
                "length": lead + consumed,
                "total_size": total,
                "content": content
            });
            if next_offset < total {
                out["next_offset"] = json!(next_offset);
            }
            let encoded = serde_json::to_string(&out).map_or(0, |s| s.len());
            if encoded <= limit || consumed == 0 {
                return Ok(out);
            }
            take = floor_utf8_boundary(slice, consumed * limit / encoded);
        }
    }
}

const BROWSER_UA: &str = "Medha/0.1";

fn http_client() -> Result<reqwest::Client, ToolError> {
    reqwest::Client::builder()
        .user_agent(BROWSER_UA)
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| ToolError::Failed(e.to_string()))
}

/// True if `ip` is a non-public address that an agent-supplied fetch must never
/// reach — loopback, RFC1918 private, link-local (incl. the 169.254.169.254
/// cloud-metadata endpoint), CGNAT, unspecified/broadcast/multicast, and the
/// IPv6 equivalents (including IPv4-mapped forms). This is the SSRF blocklist.
fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || octets[0] == 0
                || (octets[0] == 100 && (octets[1] & 0xc0) == 0x40) // 100.64.0.0/10 CGNAT
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0) // IETF protocol assignments
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 2) // TEST-NET-1
                || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19)) // benchmark
                || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100) // TEST-NET-2
                || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113) // TEST-NET-3
                || octets[0] >= 240 // reserved / limited broadcast
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(v4));
            }
            let segments = v6.segments();
            let seg0 = segments[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || segments[..6] == [0, 0, 0, 0, 0, 0] // deprecated IPv4-compatible ::/96
                || (seg0 == 0x0064 && segments[1] == 0xff9b) // NAT64 translation prefixes
                || (seg0 == 0x0100 && segments[1..4] == [0, 0, 0]) // discard-only 100::/64
                || (seg0 == 0x2001 && segments[1] <= 0x01ff) // IETF special-purpose space
                || seg0 == 0x2002 // 6to4 can encode private IPv4 destinations
                || (seg0 & 0xffc0) == 0xfe80 // link-local  fe80::/10
                || (seg0 & 0xffc0) == 0xfec0 // deprecated site-local fec0::/10
                || (seg0 & 0xfe00) == 0xfc00 // unique-local fc00::/7
                || segments[0..2] == [0x2001, 0x0db8] // documentation
                || (seg0 & 0xfff0) == 0x3ff0 // documentation 3fff::/20
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PublicTarget {
    pub(crate) host: String,
    pub(crate) addrs: Vec<SocketAddr>,
}

fn parse_host_ip(host: &str) -> Option<IpAddr> {
    host.strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host)
        .parse()
        .ok()
}

/// Validate a concrete resolution result and retain exactly those addresses for
/// the subsequent connection. Rejecting the whole set when even one answer is
/// private prevents resolver ordering and Happy-Eyeballs from selecting a
/// different trust class than the address the guard happened to inspect first.
fn validate_resolved_target(
    url: &reqwest::Url,
    addrs: impl IntoIterator<Item = SocketAddr>,
) -> Result<PublicTarget, String> {
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "blocked URL scheme '{other}' (only http/https allowed)"
            ));
        }
    }
    let host = url
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "URL has no usable port".to_string())?;
    let mut public = Vec::new();
    for addr in addrs {
        let addr = SocketAddr::new(addr.ip(), port);
        if is_blocked_ip(addr.ip()) {
            return Err(format!(
                "blocked non-public address {} for host '{host}'",
                addr.ip()
            ));
        }
        if !public.contains(&addr) {
            public.push(addr);
        }
    }
    if public.is_empty() {
        return Err(format!("no addresses resolved for host '{host}'"));
    }
    Ok(PublicTarget {
        host: host.to_string(),
        addrs: public,
    })
}

/// Resolve once, validate every answer, and return the address set that must be
/// pinned into the HTTP connector. The injected resolver makes rebinding tests
/// deterministic without touching the host's DNS configuration.
fn resolve_public_url_with<F>(url: &reqwest::Url, mut resolve: F) -> Result<PublicTarget, String>
where
    F: FnMut(&str, u16) -> std::io::Result<Vec<SocketAddr>>,
{
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "blocked URL scheme '{other}' (only http/https allowed)"
            ));
        }
    }
    let host = url
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "URL has no usable port".to_string())?;

    // IP literal: validate directly and never ask a resolver.
    if let Some(ip) = parse_host_ip(host) {
        return validate_resolved_target(url, [SocketAddr::new(ip, port)]);
    }

    let addrs =
        resolve(host, port).map_err(|e| format!("DNS resolution failed for '{host}': {e}"))?;
    validate_resolved_target(url, addrs)
}

fn resolve_public_url(url: &reqwest::Url) -> Result<PublicTarget, String> {
    resolve_public_url_with(url, |host, port| {
        (host, port)
            .to_socket_addrs()
            .map(|addresses| addresses.collect())
    })
}

/// Read a response body into memory, but abort as soon as it exceeds `max`
/// bytes — streaming rather than buffering the whole (possibly unbounded,
/// chunked) body first. A declared oversized `Content-Length` is rejected up
/// front, so the cap also bounds peak memory use.
async fn read_body_capped(resp: reqwest::Response, max: usize) -> Result<Vec<u8>, ToolError> {
    use futures::StreamExt;
    if let Some(len) = resp.content_length()
        && len as usize > max
    {
        return Err(ToolError::Failed(format!(
            "response too large: Content-Length {len} exceeds {max}-byte cap"
        )));
    }
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| ToolError::Failed(e.to_string()))?;
        if buf.len() + chunk.len() > max {
            return Err(ToolError::Failed(format!(
                "response exceeded {max}-byte cap"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Build a one-hop client whose resolver override is the exact public address
/// set already validated above. Environment proxies are disabled: a proxy
/// would otherwise perform its own, unvalidated DNS lookup for the target.
pub(crate) fn fetch_client(target: &PublicTarget) -> Result<reqwest::Client, ToolError> {
    pinned_http_client(target, BROWSER_UA, std::time::Duration::from_secs(20))
}

pub(crate) fn pinned_http_client(
    target: &PublicTarget,
    user_agent: &str,
    timeout: std::time::Duration,
) -> Result<reqwest::Client, ToolError> {
    let mut builder = reqwest::Client::builder()
        .user_agent(user_agent)
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if parse_host_ip(&target.host).is_none() {
        builder = builder.resolve_to_addrs(&target.host, &target.addrs);
    }
    builder
        .build()
        .map_err(|e| ToolError::Failed(e.to_string()))
}

/// Resolve and validate a URL on the blocking pool. The returned addresses, not
/// the hostname, are what the caller connects to.
pub(crate) async fn resolve_public_url_async(
    url: &reqwest::Url,
) -> Result<PublicTarget, ToolError> {
    let u = url.clone();
    tokio::task::spawn_blocking(move || resolve_public_url(&u))
        .await
        .map_err(|e| ToolError::Security(format!("DNS validation task failed: {e}")))?
        .map_err(ToolError::Security)
}

fn normalized_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        other => other,
    }
}

/// Defense in depth after reqwest connects: the observed peer must be one of
/// the pinned public sockets. Missing peer metadata fails closed rather than
/// silently weakening the check.
pub(crate) fn validate_connected_peer(
    peer: Option<SocketAddr>,
    target: &PublicTarget,
) -> Result<(), ToolError> {
    let peer = peer.ok_or_else(|| {
        ToolError::Security("HTTP transport did not report its connected peer".into())
    })?;
    if is_blocked_ip(peer.ip()) {
        return Err(ToolError::Security(format!(
            "connected peer is non-public: {}",
            peer.ip()
        )));
    }
    let matches_pin = target.addrs.iter().any(|pinned| {
        normalized_ip(pinned.ip()) == normalized_ip(peer.ip()) && pinned.port() == peer.port()
    });
    if !matches_pin {
        return Err(ToolError::Security(format!(
            "connected peer {peer} did not match the validated DNS address set"
        )));
    }
    Ok(())
}

/// The selected search backend. Keyless search is the default; a selected
/// provider's failure never sends the query to a different provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchProvider {
    #[default]
    Keyless,
    Tavily,
    Brave,
    Searxng,
}

impl SearchProvider {
    /// Stable lowercase id used in config.toml and credential keys.
    pub fn as_str(self) -> &'static str {
        match self {
            SearchProvider::Keyless => "duckduckgo",
            SearchProvider::Tavily => "tavily",
            SearchProvider::Brave => "brave",
            SearchProvider::Searxng => "searxng",
        }
    }
    /// Parse a config/id string; anything unrecognized → Keyless (safe default).
    pub fn from_id(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "tavily" => SearchProvider::Tavily,
            "brave" => SearchProvider::Brave,
            "searxng" => SearchProvider::Searxng,
            _ => SearchProvider::Keyless,
        }
    }
    /// Human-facing label for TUI notices/pickers.
    pub fn label(self) -> &'static str {
        match self {
            SearchProvider::Keyless => "Keyless",
            SearchProvider::Tavily => "Tavily",
            SearchProvider::Brave => "Brave",
            SearchProvider::Searxng => "SearXNG",
        }
    }
}

/// User-chosen web-search configuration, shared live between the TUI (writer)
/// and the `web.*` tools (readers) via [`SearchHandle`]. Runtime-created settings
/// capture their caller's environment once; legacy standalone tool users can
/// still opt into process environment fallback with the default settings.
#[derive(Debug, Clone, Default)]
pub struct SearchSettings {
    pub provider: SearchProvider,
    pub configuration_error: Option<String>,
    pub tavily_key: Option<String>,
    pub brave_key: Option<String>,
    pub searxng_url: Option<String>,
    pub tavily_extract: bool,
    pub tavily_crawl: bool,
    pub captured: bool,
}

/// Shared, mutable search settings. Cloned into each web tool and into the TUI
/// so `/search` takes effect mid-session without a restart.
pub type SearchHandle = Arc<Mutex<SearchSettings>>;

impl SearchSettings {
    /// Explicit key first; process lookup is only for standalone registries.
    fn tavily_key(&self) -> Option<String> {
        search_environment::key(
            self.tavily_key.as_deref(),
            self.captured,
            "MEDHA_TAVILY_API_KEY",
            "TAVILY_API_KEY",
        )
    }
    fn brave_key(&self) -> Option<String> {
        search_environment::key(
            self.brave_key.as_deref(),
            self.captured,
            "MEDHA_BRAVE_API_KEY",
            "BRAVE_API_KEY",
        )
    }
    /// SearXNG base URL — explicit value first, else `MEDHA_SEARXNG_URL`.
    fn searxng_url(&self) -> Option<String> {
        self.secret(self.searxng_url.as_deref(), "MEDHA_SEARXNG_URL")
    }

    fn secret(&self, value: Option<&str>, env: &str) -> Option<String> {
        let found = if self.captured {
            value
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        } else {
            resolve_secret(value, env)
        };
        if let Some(value) = &found {
            kernel::redact::remember_named(env, value);
        }
        found
    }
}

/// Prefer an explicit non-empty value; otherwise fall back to a non-empty env var.
fn resolve_secret(explicit: Option<&str>, env: &str) -> Option<String> {
    if let Some(v) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(v.to_string());
    }
    std::env::var(env)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Read a clone of the current search settings from a handle, tolerating a
/// poisoned lock (a tool must never panic just because some other holder did).
fn read_search(handle: &SearchHandle) -> SearchSettings {
    handle
        .lock()
        .map(|s| s.clone())
        .unwrap_or_else(|p| p.into_inner().clone())
}

struct WebSearch {
    search: SearchHandle,
}
#[async_trait]
impl Tool for WebSearch {
    fn check_outbound(&self, args: &Value) -> Result<(), ToolError> {
        let selected = outbound::selected(&read_search(&self.search)).map_err(ToolError::Failed)?;
        let destination = selected.as_ref().map_or_else(
            || keyless_search::FIRST.into(),
            outbound::Selected::destination,
        );
        kernel::egress::peek(&destination, &json!({"query":arg_str(args,"query")?}))
            .map_err(ToolError::Security)
    }
    fn name(&self) -> &str {
        "web"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Web
    }
    fn description(&self) -> &str {
        "Search the web. Returns {title, url, snippet}. Uses the provider the \
         user configured via /search; without one it tries Parallel, Exa, then DuckDuckGo, no key needed. \
         Selected provider failures are returned without switching providers. Follow up by fetching a result url."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Search query" },
                "max_results": { "type": "integer", "description": "Max results (default 8)" }
            },
            "required": ["query"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let query = arg_str(args, "query")?;
        let max = args.get("max_results").and_then(Value::as_u64).unwrap_or(8) as usize;
        let client = http_client()?;
        let cfg = read_search(&self.search);

        if let Some(selected) = outbound::selected(&cfg).map_err(ToolError::Failed)? {
            return selected.run(&client, &query, max).await;
        }
        keyless_search::search(&client, &query, max).await
    }
}

/// Brave Search API (free tier; reliable). Header auth, JSON results.
/// Tavily Search (https://api.tavily.com/search) — a search API built for LLM
/// agents: clean, ranked results with an NLP summary per source in `content`.
/// Bearer-authenticated; no scraping, so it's the most reliable backend.
async fn tavily_search(
    client: &reqwest::Client,
    query: &str,
    max: usize,
    key: &str,
) -> Result<Value, ToolError> {
    kernel::egress::check("https://api.tavily.com/search", &json!({"query":query}))
        .map_err(ToolError::Security)?;
    let body = json!({
        "query": query,
        "search_depth": "basic",
        "topic": "general",
        "max_results": max.clamp(1, 20),
    });
    let resp = client
        .post("https://api.tavily.com/search")
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"))
        .json(&body)
        .send()
        .await
        .map_err(request_failed)?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let brief: String = body.chars().take(200).collect();
        return Err(ToolError::Failed(format!("tavily {status}: {brief}")));
    }
    let v: Value = resp
        .json()
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))?;
    let mut out = Vec::new();
    if let Some(arr) = v.get("results").and_then(Value::as_array) {
        for r in arr.iter().take(max) {
            out.push(json!({
                "title": r.get("title").and_then(Value::as_str).unwrap_or(""),
                "url": r.get("url").and_then(Value::as_str).unwrap_or(""),
                "snippet": r.get("content").and_then(Value::as_str).unwrap_or(""),
            }));
        }
    }
    if out.is_empty() {
        return Err(ToolError::Failed("tavily: no results".into()));
    }
    let count = out.len();
    Ok(json!({ "query": query, "results": out, "count": count, "backend": "tavily" }))
}

/// Tavily Extract (https://api.tavily.com/extract) — LLM-optimized page reader.
/// Handles JS-heavy/anti-bot pages that a plain fetch can't; returns markdown.
async fn tavily_extract(
    client: &reqwest::Client,
    url: &str,
    key: &str,
) -> Result<Value, ToolError> {
    kernel::egress::check("https://api.tavily.com/extract", &json!({"url":url}))
        .map_err(ToolError::Security)?;
    let body = json!({ "urls": url, "extract_depth": "basic", "format": "markdown" });
    let resp = client
        .post("https://api.tavily.com/extract")
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"))
        .json(&body)
        .send()
        .await
        .map_err(request_failed)?;
    if !resp.status().is_success() {
        let status = resp.status();
        let brief: String = resp
            .text()
            .await
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect();
        return Err(ToolError::Failed(format!(
            "tavily extract {status}: {brief}"
        )));
    }
    let v: Value = resp
        .json()
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))?;
    let content = v
        .get("results")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|r| r.get("raw_content"))
        .and_then(Value::as_str);
    match content {
        Some(c) if !c.trim().is_empty() => {
            Ok(json!({ "url": url, "status": 200, "title": "", "content": c, "backend": "tavily" }))
        }
        _ => Err(ToolError::Failed(
            "tavily extract: no content returned".into(),
        )),
    }
}

/// Tavily Crawl (https://api.tavily.com/crawl) — graph-based multi-page traversal
/// from a root URL, with optional natural-language `instructions` to focus it.
async fn tavily_crawl(
    client: &reqwest::Client,
    url: &str,
    instructions: Option<&str>,
    max_depth: u64,
    limit: u64,
    key: &str,
) -> Result<Value, ToolError> {
    kernel::egress::check(
        "https://api.tavily.com/crawl",
        &json!({"url":url,"instructions":instructions}),
    )
    .map_err(ToolError::Security)?;
    let mut body = json!({
        "url": url,
        "max_depth": max_depth.clamp(1, 5),
        "limit": limit.clamp(1, 100),
        "extract_depth": "basic",
        "format": "markdown",
    });
    if let Some(i) = instructions
        && !i.trim().is_empty()
    {
        body["instructions"] = json!(i.trim());
    }
    let resp = client
        .post("https://api.tavily.com/crawl")
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"))
        .json(&body)
        .send()
        .await
        .map_err(request_failed)?;
    if !resp.status().is_success() {
        let status = resp.status();
        let brief: String = resp
            .text()
            .await
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect();
        return Err(ToolError::Failed(format!("tavily crawl {status}: {brief}")));
    }
    let v: Value = resp
        .json()
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))?;
    let base = v
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or(url)
        .to_string();
    let mut pages = Vec::new();
    if let Some(arr) = v.get("results").and_then(Value::as_array) {
        for r in arr {
            let purl = r.get("url").and_then(Value::as_str).unwrap_or("");
            // Cap per-page content so a big crawl can't blow the model's context.
            let content: String = r
                .get("raw_content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(4000)
                .collect();
            if !purl.is_empty() {
                pages.push(json!({ "url": purl, "content": content }));
            }
        }
    }
    if pages.is_empty() {
        return Err(ToolError::Failed(
            "no pages returned — the site is likely JavaScript-rendered or has few \
             crawlable links; fetch specific page URLs instead"
                .into(),
        ));
    }
    let count = pages.len();
    Ok(json!({ "base_url": base, "pages": pages, "count": count, "backend": "tavily" }))
}

async fn brave_search(
    client: &reqwest::Client,
    query: &str,
    max: usize,
    key: &str,
) -> Result<Value, ToolError> {
    kernel::egress::check(
        "https://api.search.brave.com/res/v1/web/search",
        &json!({"query":query}),
    )
    .map_err(ToolError::Security)?;
    let count = max.to_string();
    let resp = client
        .get("https://api.search.brave.com/res/v1/web/search")
        .header("X-Subscription-Token", key)
        .header("Accept", "application/json")
        .query(&[("q", query), ("count", count.as_str())])
        .send()
        .await
        .map_err(request_failed)?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(ToolError::Failed(format!("brave search {status}: {body}")));
    }
    let v: Value = resp
        .json()
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))?;
    let mut out = Vec::new();
    if let Some(arr) = v.pointer("/web/results").and_then(Value::as_array) {
        for r in arr.iter().take(max) {
            out.push(json!({
                "title": r.get("title").and_then(Value::as_str).unwrap_or(""),
                "url": r.get("url").and_then(Value::as_str).unwrap_or(""),
                "snippet": r.get("description").and_then(Value::as_str).unwrap_or(""),
            }));
        }
    }
    let count = out.len();
    Ok(json!({ "query": query, "results": out, "count": count, "backend": "brave" }))
}

/// Self-hosted SearXNG JSON API (free, no key) — the user points MEDHA_SEARXNG_URL
/// at an instance they trust.
async fn searxng_search(
    client: &reqwest::Client,
    query: &str,
    max: usize,
    base: &str,
) -> Result<Value, ToolError> {
    let url = format!("{}/search", base.trim_end_matches('/'));
    kernel::egress::check(&url, &json!({"query":query})).map_err(ToolError::Security)?;
    let resp = client
        .get(&url)
        .query(&[("q", query), ("format", "json")])
        .send()
        .await
        .map_err(request_failed)?;
    if !resp.status().is_success() {
        return Err(ToolError::Failed(format!("searxng {}", resp.status())));
    }
    let v: Value = resp
        .json()
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))?;
    let mut out = Vec::new();
    if let Some(arr) = v.get("results").and_then(Value::as_array) {
        for r in arr.iter().take(max) {
            out.push(json!({
                "title": r.get("title").and_then(Value::as_str).unwrap_or(""),
                "url": r.get("url").and_then(Value::as_str).unwrap_or(""),
                "snippet": r.get("content").and_then(Value::as_str).unwrap_or(""),
            }));
        }
    }
    let count = out.len();
    Ok(json!({ "query": query, "results": out, "count": count, "backend": "searxng" }))
}

/// Parse the `lite.duckduckgo.com/lite/` results table: result links carry
/// `class="result-link"`, snippets are in `td.result-snippet` (in document order).
fn parse_ddg_lite(html: &str, max: usize) -> Vec<Value> {
    let doc = Html::parse_document(html);
    let row_sel = Selector::parse("tr").unwrap();
    let link_sel = Selector::parse("a.result-link").unwrap();
    let snip_sel = Selector::parse("td.result-snippet, .result-snippet").unwrap();
    let mut out: Vec<Value> = Vec::new();
    let mut pending: Option<(String, String)> = None;
    let flush = |pending: &mut Option<(String, String)>, snippet: String, out: &mut Vec<Value>| {
        if let Some((title, url)) = pending.take() {
            out.push(json!({ "title": title, "url": url, "snippet": snippet }));
        }
    };
    for row in doc.select(&row_sel) {
        if out.len() >= max {
            return out;
        }
        if let Some(a) = row.select(&link_sel).next() {
            // New result row: emit any prior result that never got a snippet.
            flush(&mut pending, String::new(), &mut out);
            let title = a.text().collect::<String>().trim().to_string();
            let url = decode_ddg_url(a.value().attr("href").unwrap_or_default());
            if !title.is_empty() && !url.is_empty() {
                pending = Some((title, url));
            }
        } else if let Some(s) = row.select(&snip_sel).next() {
            let snippet = s.text().collect::<String>().trim().to_string();
            flush(&mut pending, snippet, &mut out);
        }
    }
    if out.len() < max {
        flush(&mut pending, String::new(), &mut out);
    }
    out
}

fn parse_ddg(html: &str, max: usize) -> Vec<Value> {
    let doc = Html::parse_document(html);
    // DuckDuckGo static HTML uses #links .result as container (any tag with class=result)
    let res_sel = Selector::parse("#links .result").unwrap();
    let title_sel = Selector::parse("a.result__a").unwrap();
    let snip_sel = Selector::parse(".result__snippet").unwrap();

    // Primary: structured result containers (title + snippet).
    let mut out = Vec::new();
    for el in doc.select(&res_sel) {
        if out.len() >= max {
            break;
        }
        let Some(a) = el.select(&title_sel).next() else {
            continue;
        };
        let title = a.text().collect::<String>().trim().to_string();
        let url = decode_ddg_url(a.value().attr("href").unwrap_or_default());
        if title.is_empty() || url.is_empty() {
            continue;
        }
        let snippet = el
            .select(&snip_sel)
            .next()
            .map(|s| s.text().collect::<String>().trim().to_string())
            .unwrap_or_default();
        out.push(json!({ "title": title, "url": url, "snippet": snippet }));
    }
    if !out.is_empty() {
        return out;
    }

    // Fallback: any anchor that is a DuckDuckGo result redirect (layout-robust).
    let any = Selector::parse("a").unwrap();
    for a in doc.select(&any) {
        if out.len() >= max {
            break;
        }
        let href = a.value().attr("href").unwrap_or_default();
        if !href.contains("uddg=") {
            continue;
        }
        let url = decode_ddg_url(href);
        let title = a.text().collect::<String>().trim().to_string();
        if !url.is_empty() && !title.is_empty() {
            out.push(json!({ "title": title, "url": url, "snippet": "" }));
        }
    }
    out
}

/// DuckDuckGo wraps result links as `//duckduckgo.com/l/?uddg=<encoded-url>`.
fn decode_ddg_url(href: &str) -> String {
    if let Some(i) = href.find("uddg=") {
        let enc = href[i + 5..].split('&').next().unwrap_or("");
        return urlencoding::decode(enc)
            .map(|c| c.into_owned())
            .unwrap_or_default();
    }
    if href.starts_with("http") {
        href.to_string()
    } else if href.starts_with("//") {
        format!("https:{href}")
    } else {
        String::new()
    }
}

struct WebFetch {
    search: SearchHandle,
}
#[async_trait]
impl Tool for WebFetch {
    fn check_outbound(&self, args: &Value) -> Result<(), ToolError> {
        kernel::egress::peek("web.fetch", &json!({"url":arg_str(args,"url")?}))
            .map_err(ToolError::Security)
    }
    fn name(&self) -> &str {
        "web"
    }
    fn icon(&self) -> &'static str {
        "↓"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Web
    }
    fn description(&self) -> &str {
        "Fetch a web page and return its readable content as Markdown (free plain \
         fetch; Tavily extraction is used only when explicitly enabled in saved \
         search settings). For crawling a whole site, crawl it."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "url": { "type": "string", "description": "Absolute URL to fetch" } },
            "required": ["url"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let url = arg_str(args, "url")?;
        match fetch_plain(&url).await {
            Ok(v) => Ok(v),
            Err(error @ ToolError::Security(_)) => Err(error),
            Err(e) => {
                let settings = read_search(&self.search);
                if let Some(key) = settings
                    .tavily_extract
                    .then(|| settings.tavily_key())
                    .flatten()
                {
                    return tavily_extract(&http_client()?, &url, &key)
                        .await
                        .map_err(|te| {
                            ToolError::Failed(format!("plain fetch failed ({e}); {te}"))
                        });
                }
                Err(e)
            }
        }
    }
}

#[cfg(test)]
#[path = "fetch_errors_tests.rs"]
mod fetch_errors_tests;

/// A failed request with what lies under it: "error sending request" alone does not say whether DNS, TLS or the
/// connection failed.
fn request_failed(error: reqwest::Error) -> ToolError {
    let mut said = error.to_string();
    let mut cause = std::error::Error::source(&error);
    while let Some(inner) = cause {
        let text = inner.to_string();
        if !said.contains(&text) {
            said.push_str(": ");
            said.push_str(&text);
        }
        cause = inner.source();
    }
    ToolError::Failed(said)
}

/// Free plain HTTP fetch → Markdown. Returns Err on network failure or a non-2xx
/// status. A saved extraction setting is required for any third-party rescue.
async fn fetch_plain(url: &str) -> Result<Value, ToolError> {
    kernel::egress::check("web.fetch", &json!({"url":url})).map_err(ToolError::Security)?;
    let parsed =
        reqwest::Url::parse(url).map_err(|e| ToolError::Failed(format!("invalid URL: {e}")))?;

    let mut current = parsed;
    // Resolve once for this hop. The resulting address set is both validated
    // and pinned into its one-hop client, closing the DNS check/use gap.
    let mut target = resolve_public_url_async(&current).await?;
    let mut hops = 0u8;
    let resp = loop {
        let client = fetch_client(&target)?;
        let r = client
            .get(current.clone())
            .send()
            .await
            .map_err(request_failed)?;
        validate_connected_peer(r.remote_addr(), &target)?;
        if !r.status().is_redirection() {
            break r;
        }
        hops += 1;
        if hops > 5 {
            return Err(ToolError::Failed("too many redirects".into()));
        }
        let loc = r
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| ToolError::Failed("redirect without a Location header".into()))?;
        let next = current
            .join(loc)
            .map_err(|e| ToolError::Failed(format!("bad redirect target: {e}")))?;
        kernel::egress::check("web.fetch", &json!({"url":next.as_str()}))
            .map_err(ToolError::Security)?;
        target = resolve_public_url_async(&next)
            .await
            .map_err(|error| match error {
                ToolError::Security(message) => {
                    ToolError::Security(format!("blocked redirect: {message}"))
                }
                other => other,
            })?;
        current = next;
    };
    let status = resp.status();
    let code = status.as_u16();
    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    // PDFs need the raw bytes (decoding to text would corrupt them), so
    // branch before `.text()`. arXiv & friends serve `application/pdf`; also
    // catch a `.pdf` URL in case the type header is generic.
    if status.is_success()
        && (ctype.contains("pdf") || url.split('?').next().unwrap_or(url).ends_with(".pdf"))
    {
        let bytes = read_body_capped(resp, 25 * 1024 * 1024).await?;
        // Panic-isolated on the blocking pool: a malformed PDF that makes the
        // extractor panic degrades to a message, it never takes down the run.
        let text = tokio::task::spawn_blocking(move || extract_pdf_text(&bytes))
            .await
            .unwrap_or_else(|_| "[web fetch: PDF extraction failed]".to_string());
        return Ok(json!({ "url": url, "status": code, "title": "", "content": text }));
    }

    // A blocked/erroring page (403/404/5xx) → error so we can try Tavily Extract.
    if !status.is_success() {
        return Err(ToolError::Failed(format!("HTTP {code}")));
    }

    let raw = read_body_capped(resp, 16 * 1024 * 1024).await?;
    fetched_page(url, code, &ctype, raw).await
}

/// A fetched body for the model: data as it came, HTML and text as Markdown, else its type and size.
async fn fetched_page(url: &str, code: u16, ctype: &str, raw: Vec<u8>) -> Result<Value, ToolError> {
    let body = String::from_utf8_lossy(&raw).into_owned();
    if ["json", "javascript", "yaml", "toml", "csv"]
        .iter()
        .any(|kind| ctype.contains(kind))
    {
        return Ok(json!({ "url": url, "status": code, "title": "", "content": body }));
    }
    let title = extract_title(&body);

    // Only HTML/text is converted. Binary content (PDF, images, …) must NOT
    // be fed to the recursive HTML parser: on non-HTML bytes it can recurse
    // until the worker stack overflows, which aborts the whole process
    // (uncatchable). Report the type plainly instead.
    let texty = ctype.contains("html")
        || ctype.contains("xml")
        || ctype.starts_with("text/")
        || (ctype.is_empty() && body.trim_start().starts_with('<'));
    if !texty {
        let kind = if ctype.is_empty() {
            "binary content"
        } else {
            ctype
        };
        return Ok(json!({
            "url": url, "status": code, "title": title,
            "content": format!(
                "[web fetch: {kind} ({} bytes) is not an HTML/text page — cannot convert to Markdown]",
                body.len()
            )
        }));
    }

    // Conversion is CPU-bound and recursive → off the async workers and onto
    // a large-stack thread (inside `html_to_markdown`) so it can't abort us.
    let markdown = tokio::task::spawn_blocking(move || html_to_markdown(&body))
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))?;
    Ok(json!({ "url": url, "status": code, "title": title, "content": markdown }))
}

struct WebCrawl {
    search: SearchHandle,
}
#[async_trait]
impl Tool for WebCrawl {
    fn check_outbound(&self, args: &Value) -> Result<(), ToolError> {
        kernel::egress::peek("https://api.tavily.com/crawl", &json!({"url":arg_str(args,"url")?,"instructions":args.get("instructions").and_then(Value::as_str)})).map_err(ToolError::Security)
    }
    fn name(&self) -> &str {
        "web"
    }
    fn icon(&self) -> &'static str {
        "⇊"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Web
    }
    fn description(&self) -> &str {
        "Fetch content from MANY pages under ONE site/root in a single call (Tavily; \
         requires explicit saved tavily_crawl permission and a Tavily key). Use this — \
         instead of fetching page by page — when the task needs multiple pages of the SAME site, e.g. 'read all \
         the docs under this URL', 'every posting on this careers page', 'summarize \
         this whole section'. Give natural-language `instructions` to focus it (e.g. \
         'pages about pricing'). NOT for: a single known page, or finding pages across different sites."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn timeout(&self, _args: &Value) -> Option<std::time::Duration> {
        // A multi-page crawl (`limit` up to 100) is one long request and can't
        // finish inside 60s; give it a wider ceiling.
        Some(std::time::Duration::from_secs(300)) // 5 min
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "Root URL to start crawling" },
                "instructions": { "type": "string", "description": "Optional: what to look for, in natural language" },
                "max_depth": { "type": "integer", "description": "How far from the root to follow links (1-5, default 1)" },
                "limit": { "type": "integer", "description": "Max pages to process (default 20)" }
            },
            "required": ["url"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let url = arg_str(args, "url")?;
        let instructions = args.get("instructions").and_then(Value::as_str);
        let max_depth = args.get("max_depth").and_then(Value::as_u64).unwrap_or(1);
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20);
        let settings = read_search(&self.search);
        if !settings.tavily_crawl {
            return Err(ToolError::Failed("Tavily crawl is off; explicitly enable search.tavily_crawl in saved settings to send URLs and instructions to Tavily".into()));
        }
        let key = settings.tavily_key().ok_or_else(|| {
            ToolError::Failed(
                "a web crawl needs a Tavily API key — set one with /search (choose Tavily) \
                 or MEDHA_TAVILY_API_KEY"
                    .into(),
            )
        })?;
        tavily_crawl(&http_client()?, &url, instructions, max_depth, limit, &key).await
    }
}

/// Everything that reaches out to the open web: finding pages, reading one, and
/// reading many under one root. Three verbs behind `op` because they are always
/// used in sequence — search, then fetch what it returned — and because each
/// needs the other two named to be chosen correctly.
struct Web {
    search: WebSearch,
    fetch: WebFetch,
    crawl: WebCrawl,
}

impl Web {
    fn new(search: SearchHandle) -> Self {
        Self {
            search: WebSearch {
                search: Arc::clone(&search),
            },
            fetch: WebFetch {
                search: Arc::clone(&search),
            },
            crawl: WebCrawl { search },
        }
    }

    fn op<'a>(&'a self, args: &Value) -> Result<&'a dyn Tool, ToolError> {
        match args.get("op").and_then(Value::as_str) {
            Some("search") => Ok(&self.search),
            Some("fetch") => Ok(&self.fetch),
            Some("crawl") => Ok(&self.crawl),
            // Nothing to guess from: a missing `op` with a `url` is a fetch and
            // with a `query` a search, which is what the model meant either way.
            None if args.get("url").is_some() => Ok(&self.fetch),
            None if args.get("query").is_some() => Ok(&self.search),
            other => Err(ToolError::Args(format!(
                "web needs op: \"search\", \"fetch\", or \"crawl\" (got {})",
                other.unwrap_or("nothing")
            ))),
        }
    }
}

#[async_trait]
impl Tool for Web {
    fn check_outbound(&self, args: &Value) -> Result<(), ToolError> {
        self.op(args)?.check_outbound(args)
    }
    fn name(&self) -> &str {
        "web"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Web
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn description(&self) -> &str {
        "Reach the open web.\n\
         \n\
         `op: \"search\"` — find pages by `query`. Returns {title, url, snippet}; \
         uses the configured provider, or without one Parallel, Exa, then DuckDuckGo. \
         A configured provider never falls back to another. Follow up by fetching a result's url.\n\
         `op: \"fetch\"` — read ONE known `url` as Markdown. Third-party Tavily \
         extraction requires an explicit saved setting as well as a key.\n\
         `op: \"crawl\"` — read MANY pages under one root `url` in a single call \
         (explicit saved Tavily crawl setting and key required). Use it instead of fetching page by page when the \
         task spans one site: 'read all the docs under this URL', 'every posting \
         on this careers page'. Narrow it with natural-language `instructions`. \
         Not for a single page, and not for finding pages across different sites."
    }
    fn timeout(&self, args: &Value) -> Option<std::time::Duration> {
        match self.op(args) {
            Ok(tool) => tool.timeout(args),
            Err(_) => Some(TOOL_TIMEOUT),
        }
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["search", "fetch", "crawl"], "description": "Which verb; defaults to search with a query, fetch with a url" },
                "query": { "type": "string", "description": "search: what to look for" },
                "max_results": { "type": "integer", "description": "search: max results (default 8)" },
                "url": { "type": "string", "description": "fetch: the page; crawl: the root to start from" },
                "instructions": { "type": "string", "description": "crawl: what to look for, in natural language" },
                "max_depth": { "type": "integer", "description": "crawl: how far from the root to follow links (1-5, default 1)" },
                "limit": { "type": "integer", "description": "crawl: max pages to process (default 20)" }
            }
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        self.op(args)?.execute(args).await
    }
}

struct Clarify {
    asker: ClarifyHandle,
}

impl Clarify {
    /// Parse + validate the `questions` argument into kernel `Question`s.
    /// Bounds mirror a structured-question UI (AskUserQuestion-style): 1–4
    /// questions, 2–5 options each — enough to be useful, few enough to render.
    fn parse_questions(args: &Value) -> Result<Vec<kernel::Question>, ToolError> {
        // Some models double-encode nested JSON, sending `questions` as a string
        // that contains the array. Accept either the array or a JSON-string of it.
        let raw: Vec<Value> = match args.get("questions") {
            Some(Value::Array(a)) => a.clone(),
            Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                .ok()
                .and_then(|v| match v {
                    Value::Array(a) => Some(a),
                    _ => None,
                })
                .ok_or_else(|| ToolError::Args("expected an array 'questions'".into()))?,
            _ => return Err(ToolError::Args("expected an array 'questions'".into())),
        };
        if raw.is_empty() || raw.len() > 4 {
            return Err(ToolError::Args("provide 1–4 questions".into()));
        }
        let mut out = Vec::with_capacity(raw.len());
        for q in &raw {
            let prompt = q
                .get("question")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    ToolError::Args("each question needs a non-empty 'question'".into())
                })?
                .to_string();
            let header = q
                .get("header")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let multi_select = q
                .get("multi_select")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let opts = q
                .get("options")
                .and_then(Value::as_array)
                .ok_or_else(|| ToolError::Args("each question needs an 'options' array".into()))?;
            if opts.len() < 2 {
                return Err(ToolError::Args(
                    "each question needs at least 2 options".into(),
                ));
            }
            // Models sometimes overshoot the 5-option UI cap; keep the first 5
            // rather than failing the whole call.
            let opts = &opts[..opts.len().min(5)];
            let options = opts
                .iter()
                .map(|o| {
                    let label = o
                        .get("label")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| ToolError::Args("each option needs a 'label'".into()))?
                        .to_string();
                    Ok(kernel::QOption {
                        label,
                        description: o
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        recommended: o
                            .get("recommended")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    })
                })
                .collect::<Result<Vec<_>, ToolError>>()?;
            out.push(kernel::Question {
                prompt,
                header,
                options,
                multi_select,
            });
        }
        Ok(out)
    }
}

#[async_trait]
impl Tool for Clarify {
    fn name(&self) -> &str {
        "clarify"
    }
    fn icon(&self) -> &'static str {
        "?"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Plan
    }
    fn description(&self) -> &str {
        "Ask the user one or more multiple-choice questions BEFORE proceeding, when \
         the task is materially ambiguous (missing target, several valid \
         interpretations, a consequential fork). HARD LIMITS: 1–4 questions, and \
         each question MUST have between 2 and 5 options — never more than 5 (pick \
         the 5 most useful and let the user type their own for the rest). Mark one \
         option `recommended`; set `multi_select` for checkboxes. The user can also \
         type their own answer. Returns their choices. Don't use it for trivial \
         decisions you can make yourself — only when guessing wrong would waste \
         real work."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn timeout(&self, _args: &Value) -> Option<std::time::Duration> {
        // A human question has NO deadline — the agent must wait for the user, not
        // give up after 60s and proceed on its own. The user can always Esc to
        // dismiss the form (→ skipped) or cancel the turn.
        None
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "description": "1 to 4 questions (maximum 4).",
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": { "type": "string", "description": "The full question" },
                            "header": { "type": "string", "description": "Short label/chip, e.g. 'Auth method'" },
                            "multi_select": { "type": "boolean", "description": "true = checkboxes (any number); false = pick one" },
                            "options": {
                                "type": "array",
                                "description": "Between 2 and 5 options — never more than 5.",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "label": { "type": "string" },
                                        "description": { "type": "string" },
                                        "recommended": { "type": "boolean" }
                                    },
                                    "required": ["label"]
                                }
                            }
                        },
                        "required": ["question", "options"]
                    }
                }
            },
            "required": ["questions"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let questions = Self::parse_questions(args)?;
        let prompts: Vec<String> = questions.iter().map(|q| q.prompt.clone()).collect();

        let asker = self.asker.lock().ok().and_then(|g| g.clone());
        let Some(asker) = asker.filter(|asker| asker.available()) else {
            // No interactive surface (headless/CI). Never block — tell the model
            // to proceed on its own best judgment.
            return Ok(json!({
                "skipped": true,
                "note": "no interactive user is available — proceed using your best judgment"
            }));
        };

        match asker.ask(questions).await {
            Some(answers) => {
                let out: Vec<Value> = prompts
                    .iter()
                    .zip(answers.iter())
                    .map(
                        |(q, a)| json!({ "question": q, "selected": a.selected, "other": a.other }),
                    )
                    .collect();
                Ok(json!({ "answers": out }))
            }
            None => Ok(json!({
                "skipped": true,
                "note": "the user dismissed the question — proceed using your best judgment"
            })),
        }
    }
}

fn extract_title(html: &str) -> String {
    Regex::new(r"(?is)<title[^>]*>(.*?)</title>")
        .ok()
        .and_then(|re| re.captures(html))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string())
        .unwrap_or_default()
}

/// Strip script/style noise, then convert to Markdown (free, no headless
/// browser). The converter walks the DOM recursively, so two guards keep it
/// from overflowing the stack and aborting the process: the input is capped,
/// and the parse runs on a thread with a large stack (deeply nested but valid
/// HTML would otherwise blow the default 2 MB worker stack).
fn html_to_markdown(html: &str) -> String {
    const MAX_INPUT: usize = 4 * 1024 * 1024;
    let truncated = if html.len() > MAX_INPUT {
        let mut end = MAX_INPUT;
        while !html.is_char_boundary(end) {
            end -= 1;
        }
        &html[..end]
    } else {
        html
    };
    let no_script = Regex::new(r"(?is)<script.*?</script>")
        .unwrap()
        .replace_all(truncated, "");
    let cleaned = Regex::new(r"(?is)<style.*?</style>")
        .unwrap()
        .replace_all(&no_script, "")
        .into_owned();

    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || htmd::convert(&cleaned).unwrap_or_default())
        .ok()
        .and_then(|h| h.join().ok())
        .filter(|markdown| !markdown.trim().is_empty())
        .unwrap_or_else(|| "[web fetch: page too complex to convert to Markdown]".to_string())
}

/// Extract the text of a PDF (e.g. an arXiv paper) so a web fetch returns
/// something useful instead of refusing binary. Size-capped; empty output means
/// a scanned/image PDF with no embedded text layer (we don't OCR).
fn extract_pdf_text(bytes: &[u8]) -> String {
    const MAX_PDF: usize = 25 * 1024 * 1024;
    const MAX_OUT: usize = 400 * 1024;
    if bytes.len() > MAX_PDF {
        return format!(
            "[web fetch: PDF too large to extract ({} bytes)]",
            bytes.len()
        );
    }
    match pdf_extract::extract_text_from_mem(bytes) {
        Ok(text) => {
            let text = text.trim();
            if text.is_empty() {
                "[web fetch: PDF has no extractable text layer (likely scanned images)]".to_string()
            } else if text.len() > MAX_OUT {
                let mut end = MAX_OUT;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                format!(
                    "{}\n\n[…truncated; {} total chars]",
                    &text[..end],
                    text.len()
                )
            } else {
                text.to_string()
            }
        }
        Err(e) => format!("[web fetch: could not extract PDF text: {e}]"),
    }
}

/// The environment handed to `shell.exec` children: the current process env
/// filtered down to a non-secret allowlist. Everything else (provider/API keys
/// like TAVILY_API_KEY/BRAVE_API_KEY and any other injected secrets) is dropped,
/// so an arbitrary shell command can't read them out of the environment.
fn shell_env() -> Vec<(String, String)> {
    const ALLOW: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "PWD",
        "OLDPWD",
        "TMPDIR",
        "TMP",
        "TEMP",
        "LANG",
        "LANGUAGE",
        "TERM",
        "TERMINFO",
        "TZ",
        "COLUMNS",
        "LINES",
        // Toolchain locators (paths, not secrets) so builds/tests still work.
        "CARGO_HOME",
        "RUSTUP_HOME",
        "GOPATH",
        "GOROOT",
        "GOCACHE",
        "JAVA_HOME",
        "NODE_PATH",
        "NVM_DIR",
        "PYENV_ROOT",
        "VIRTUAL_ENV",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        // Windows system paths: PowerShell fails to load without SystemRoot.
        "SystemRoot",
        "WINDIR",
        "SystemDrive",
        "COMSPEC",
        "PATHEXT",
        "PSModulePath",
        "POWERSHELL",
        "PWSH",
        "USERNAME",
        "USERDOMAIN",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "APPDATA",
        "LOCALAPPDATA",
        "ProgramData",
        "ALLUSERSPROFILE",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "CommonProgramFiles",
        "CommonProgramFiles(x86)",
        "CommonProgramW6432",
        "OS",
        "PROCESSOR_ARCHITECTURE",
        "NUMBER_OF_PROCESSORS",
    ];
    // Looked up one name at a time: Windows matches `PATH` to its `Path`, an exact filter would not.
    let named = ALLOW.iter().filter_map(|name| {
        let value = std::env::var_os(name)?.into_string().ok()?;
        Some((name.to_string(), value))
    });
    let locale = std::env::vars_os().filter_map(|(key, value)| {
        let key = key
            .into_string()
            .ok()
            .filter(|key| key.starts_with("LC_"))?;
        Some((key, value.into_string().ok()?))
    });
    let mut env: Vec<_> = named.chain(locale).collect();
    // Without PATHEXT, Windows cannot run `npm` or `git` by name.
    if cfg!(windows) && !env.iter().any(|(key, _)| key == "PATHEXT") {
        env.push(("PATHEXT".into(), ".COM;.EXE;.BAT;.CMD".into()));
    }
    env
}

/// True if `program` resolves on the current PATH (or is an existing absolute
/// path). Used to report "not installed" before invoking a checker, since under
/// a sandbox wrapper a missing target no longer surfaces as a spawn error.
fn program_on_path(program: &str) -> bool {
    let p = std::path::Path::new(program);
    if p.is_absolute() {
        return p.exists();
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).exists()))
        .unwrap_or(false)
}

struct ShellExec {
    sbx: Arc<WorkspaceSandbox>,
    tasks: Arc<TaskTable>,
    /// Names the interpreter that actually runs the line, so the model writes for it.
    description: String,
}

impl ShellExec {
    fn new(sbx: Arc<WorkspaceSandbox>, tasks: Arc<TaskTable>) -> Self {
        let syntax = match sandbox::exec::shell_name(sbx.exec_backend_label()) {
            "PowerShell" => {
                "The line runs in Windows PowerShell, not a POSIX shell: write PowerShell \
                 (Get-ChildItem, Select-String, Get-Content; $null, not /dev/null)."
            }
            "cmd" => {
                "The line runs in Windows cmd.exe, not a POSIX shell: write cmd \
                 (dir, findstr, type; NUL, not /dev/null)."
            }
            "bash" => "The line runs with bash -c.",
            "Git Bash" => {
                "The line runs with Git Bash on Windows: avoid bash-only syntax such as \
                 ${PIPESTATUS[0]}."
            }
            _ => {
                "The line runs with sh -c (Git Bash, PowerShell or cmd on Windows): avoid \
                 bash-only syntax such as ${PIPESTATUS[0]}."
            }
        };
        let description = [
            "Run a shell command in the workspace and capture stdout, stderr and exit code: \
             builds, tests, git, pipelines. Use edit to change files and glob/grep to find \
             them. Set network=true for installs and downloads; access is requested before it \
             runs. Outside the workspace, name absolute folders in read_paths or write_paths.",
            syntax,
            "Do not pipe into head or tail or silence errors: long output is already shortened \
             and stored whole, and a pipeline's status hides a failure. Write and run a \
             throwaway script in one command, not a file write and then a run. Writing \
             commands are backed up for undo. To see a web page, use read with render: true.",
            "A `cmd > log 2>&1 &` process keeps running after the command and is named in \
             the result; all else ends with it.",
        ]
        .join(" ");
        Self {
            sbx,
            tasks,
            description,
        }
    }
}

/// Validated once before approval and again before spawning. Canonical paths
/// prevent a symlink change between review and execution from widening a grant.
struct ShellPlan {
    command: String,
    workdir: std::path::PathBuf,
    timeout_s: Option<u64>,
    /// A `timeout_s` past the maximum, run at the maximum instead of failing the call.
    asked_timeout_s: Option<u64>,
    access: kernel::ExecutionAccess,
    background: bool,
    /// Outlives this chat closing, until stopped.
    keep_running: bool,
    tty: bool,
    notify_every: Option<std::time::Duration>,
}

impl ShellPlan {
    fn parse(args: &Value, sbx: &WorkspaceSandbox) -> Result<Self, ToolError> {
        let command = arg_str(args, "command")?;
        let background = args
            .get("background")
            .map_or(Some(false), Value::as_bool)
            .ok_or_else(|| ToolError::Args("background must be a boolean".into()))?;
        let keep_running = args
            .get("keep_running")
            .map_or(Some(false), Value::as_bool)
            .ok_or_else(|| ToolError::Args("keep_running must be a boolean".into()))?;
        if keep_running && !background {
            return Err(ToolError::Args(
                "keep_running needs background: true".into(),
            ));
        }
        let tty = args
            .get("tty")
            .map_or(Some(false), Value::as_bool)
            .ok_or_else(|| ToolError::Args("tty must be a boolean".into()))?;
        let notify_every = match args.get("notify_every") {
            None => None,
            Some(value) => match value.as_u64() {
                Some(0) => None,
                Some(seconds) => Some(std::time::Duration::from_secs(
                    seconds.max(TASK_NOTIFY_MIN_SECS),
                )),
                None => {
                    return Err(ToolError::Args(
                        "notify_every must be a whole number of seconds".into(),
                    ));
                }
            },
        };
        if tty && !matches!(sbx.backend_label(), "host" | "native") {
            return Err(ToolError::Args(
                "tty is not available here: it needs native or host execution".into(),
            ));
        }
        let asked = args
            .get("timeout_s")
            .map(|value| {
                value
                    .as_u64()
                    .filter(|seconds| *seconds >= 1)
                    .ok_or_else(|| {
                        ToolError::Args("timeout_s must be an integer from 1 to 600".into())
                    })
            })
            .transpose()?;
        let timeout_s = asked.map(|seconds| seconds.min(SHELL_TIMEOUT_MAX_SECS));
        let asked_timeout_s = asked.filter(|seconds| *seconds > SHELL_TIMEOUT_MAX_SECS);
        let network = args
            .get("network")
            .map_or(Some(false), Value::as_bool)
            .ok_or_else(|| ToolError::Args("network must be a boolean".into()))?;
        let workdir = match args.get("workdir") {
            None => sbx.root().to_path_buf(),
            Some(value) => {
                if !matches!(sbx.backend_label(), "host" | "native") {
                    return Err(ToolError::Args(
                        "workdir is supported by native and host execution only".into(),
                    ));
                }
                let path = value
                    .as_str()
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| ToolError::Args("workdir must be a directory path".into()))?;
                let path = sbx.root().join(path);
                path.canonicalize()
                    .ok()
                    .filter(|path| path.is_dir())
                    .ok_or_else(|| {
                        ToolError::Args("workdir must be an existing directory".into())
                    })?
            }
        };
        let outside_sandbox = args
            .get("outside_sandbox")
            .map_or(Some(false), Value::as_bool)
            .ok_or_else(|| ToolError::Args("outside_sandbox must be a boolean".into()))?;
        let mut access = kernel::ExecutionAccess {
            network,
            outside_sandbox,
            ..Default::default()
        };
        for (key, paths) in [
            ("read_paths", &mut access.read_paths),
            ("write_paths", &mut access.write_paths),
        ] {
            if let Some(value) = args.get(key) {
                let entries = value
                    .as_array()
                    .filter(|entries| entries.len() <= 16)
                    .ok_or_else(|| {
                        ToolError::Args(format!(
                            "{key} must be an array of at most 16 absolute directories"
                        ))
                    })?;
                for value in entries {
                    let path = value
                        .as_str()
                        .map(std::path::Path::new)
                        .filter(|path| path.is_absolute())
                        .and_then(|path| path.canonicalize().ok())
                        .filter(|path| path.is_dir())
                        .ok_or_else(|| {
                            ToolError::Args(format!(
                                "{key} must contain existing absolute directories"
                            ))
                        })?;
                    paths.push(path);
                }
            }
        }
        if workdir != sbx.root() {
            access.read_paths.push(workdir.clone());
        }
        Ok(Self {
            command,
            workdir,
            timeout_s,
            asked_timeout_s,
            access,
            background,
            keep_running,
            tty,
            notify_every,
        })
    }
}

/// Seconds since `started`, to one decimal: enough to tell a slow step from a quick one.
fn wall_seconds(started: std::time::Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 10.0).round() / 10.0
}

/// Foreground waits: a watched chat hands a command to the background after the first, never later; an unwatched
/// run stops it at the second, or at the model's own `timeout_s` up to the maximum.
const SHELL_HANDOVER_SECS: u64 = 30;
const SHELL_TIMEOUT_SECS: u64 = 300;
const SHELL_TIMEOUT_MAX_SECS: u64 = 600;
/// How often a running command is checked for a resolver failure. Short enough
/// that the grant card arrives while the user is still watching the command.
const NET_DENIAL_POLL: std::time::Duration = std::time::Duration::from_millis(250);
/// Silence after a resolver failure before the command is treated as stuck.
/// Under npm's first 10 s retry back-off, yet long enough that a working command on a busy machine is not killed.
const NET_DENIAL_GRACE: std::time::Duration = std::time::Duration::from_secs(8);

/// Why a bounded foreground wait ended.
enum ShellWait {
    Finished,
    /// Blocked on the network and no longer making progress.
    NetStalled,
    Deadline,
    /// The person sent it to the background.
    Released,
}

/// A process retains at most 1.5 MB across stdout/stderr in `sandbox::exec`.
/// Admission control therefore bounds live shell capture to about 48 MB, and
/// the separate completed-result cache below retains at most another 8 MiB.
const MAX_ACTIVE_SHELL_TASKS: usize = 32;
const MAX_RECENT_SHELL_TASKS: usize = 64;
/// Most bytes ended commands' output files may hold together, kept for the model to read.
const KEPT_OUTPUT_BYTES: u64 = 512 * 1024 * 1024;
const MAX_RECENT_SHELL_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const RECENT_SHELL_TASK_TTL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const MAX_TASK_COMMAND_BYTES: usize = 4096;
/// The end of each stream carried in the note that a background command finished.
const TASK_NOTE_OUTPUT: usize = 2_000;
const TASK_NOTIFY_MIN_SECS: u64 = 60;
/// How long `until` waits when no `wait_s` is given.
const TASK_WAIT_DEFAULT_SECS: u64 = 30;
/// The longest one `task.output` call waits, so a check never holds the turn for long.
const TASK_WAIT_MAX_SECS: u64 = 300;
const NETWORK_DISABLED_HINT: &str = "The active sandbox denies network access. Set network=true to \
     request a grant before running. This command was not automatically replayed; inspect partial \
     side effects before rerunning. The original error may also have another cause.";

/// Add configuration context to otherwise opaque resolver/socket failures.
///
/// DNS libraries report the same errors for a real lookup failure and for an OS
/// policy rejection, so this deliberately does not attribute causality — it only
/// states the independently known sandbox posture. `denies_network` is the
/// backend's config intent, not proof of enforcement.
fn network_disabled_hint(denies_network: bool, stdout: &str, stderr: &str) -> Option<&'static str> {
    sandbox::network_denial_signature(stdout, stderr, denies_network)
        .then_some(NETWORK_DISABLED_HINT)
}

#[derive(Debug, Clone, Copy)]
struct TaskLimits {
    max_active: usize,
    max_recent: usize,
    max_recent_bytes: usize,
    recent_ttl: std::time::Duration,
}

impl Default for TaskLimits {
    fn default() -> Self {
        Self {
            max_active: MAX_ACTIVE_SHELL_TASKS,
            max_recent: MAX_RECENT_SHELL_TASKS,
            max_recent_bytes: MAX_RECENT_SHELL_OUTPUT_BYTES,
            recent_ttl: RECENT_SHELL_TASK_TTL,
        }
    }
}

/// Shared registry of owned shell processes. One per session, created in
/// [`ToolRegistry::with_workspace`] and shared by `shell.exec` and the `task.*`
/// inspection/stop tools.
struct TaskTable {
    inner: std::sync::Mutex<TaskTableState>,
    seq: std::sync::atomic::AtomicU64,
    limits: TaskLimits,
    /// One message per task at most, and running tasks are capped, so this cannot grow without bound.
    endings: tokio::sync::mpsc::UnboundedSender<kernel::TaskEnd>,
    /// Until a chat takes this, nobody would hear a task end, so commands are not left running.
    endings_rx: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<kernel::TaskEnd>>>,
    /// Foreground waits now running, and the signal that ends them when the person asks.
    waiting: std::sync::atomic::AtomicUsize,
    release: tokio::sync::Notify,
    /// This chat's folder for commands left running. Set only when a chat listens for their ends.
    records: std::sync::OnceLock<std::path::PathBuf>,
    /// Set as the chat ends: a command ending from then on keeps its record for the chat reopened later.
    ending: std::sync::atomic::AtomicBool,
}

/// What the watcher of a background command needs to know to report it.
struct TaskReport {
    id: String,
    intent_id: String,
    backup: Option<Value>,
    notify_every: Option<std::time::Duration>,
    origin: TaskOrigin,
}

/// How a background command came to be reported.
#[derive(Clone, Copy)]
enum TaskOrigin {
    Started,
    /// An earlier backend started it, and it was still alive when this one looked.
    FoundRunning,
    /// An earlier backend started it, and it had stopped by the time this one looked.
    FoundStopped,
}

/// Counts one foreground wait for as long as it lasts, including when its future is dropped.
struct ForegroundWait<'a>(&'a TaskTable);

impl<'a> ForegroundWait<'a> {
    fn new(tasks: &'a TaskTable) -> Self {
        tasks
            .waiting
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(tasks)
    }
}

impl Drop for ForegroundWait<'_> {
    fn drop(&mut self) {
        self.0
            .waiting
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[derive(Default)]
struct TaskTableState {
    /// Reservations count before process spawn, so a burst cannot create
    /// thousands of children and discover the limit only afterwards.
    reservations: HashMap<String, String>,
    active: HashMap<String, TaskEntry>,
    recent: HashMap<String, CompletedTask>,
    recent_lru: VecDeque<String>,
    recent_bytes: usize,
}

/// The commands of a chat's kept tasks that still run, read from its task records; a process
/// that ended, or whose id now names another process, is not counted.
pub fn running_kept_tasks(records: &std::path::Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(records) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| {
            serde_json::from_slice::<Value>(&std::fs::read(entry.path()).ok()?).ok()
        })
        .filter(|record| record["keep_running"] == true)
        .filter(|record| {
            let started = record["started"].as_str().unwrap_or_default();
            let pid = record["pid"].as_u64().map(|pid| pid as u32);
            !started.is_empty()
                && pid.and_then(sandbox::exec::process_start).as_deref() == Some(started)
        })
        .filter_map(|record| record["command"].as_str().map(str::to_owned))
        .collect()
}

struct TaskEntry {
    proc: sandbox::exec::BgProc,
    command: String,
    /// How far `task.output` has read stdout and stderr.
    read: (u64, u64),
    /// Outlives this chat closing, until stopped.
    keep: bool,
    /// Left running when its foreground wait ran out.
    handed_over: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalTaskStatus {
    Exited,
    TimedOut,
    NetBlocked,
}

impl TerminalTaskStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Exited => "exited",
            Self::TimedOut => "timed_out",
            Self::NetBlocked => "net_blocked",
        }
    }
}

struct CompletedTask {
    command: String,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    stdout_truncated: bool,
    stderr_truncated: bool,
    status: TerminalTaskStatus,
    finished_at: std::time::Instant,
    /// Stdout and stderr `task.output` has not returned yet; `None` when it has read nothing.
    unread: Option<(String, String)>,
}

impl CompletedTask {
    fn capture(entry: TaskEntry, status: TerminalTaskStatus) -> Self {
        let (stdout, stderr) = entry.proc.snapshot();
        let (stdout_truncated, stderr_truncated) = entry.proc.truncation();
        let unread = (entry.read != (0, 0)).then(|| {
            let (out, err, _) = entry.proc.output_since(entry.read);
            (out, err)
        });
        Self {
            unread,
            command: entry.command,
            exit_code: entry.proc.exit_code(),
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
            status,
            finished_at: std::time::Instant::now(),
        }
    }

    fn retained_bytes(&self) -> usize {
        self.command
            .len()
            .saturating_add(self.stdout.len())
            .saturating_add(self.stderr.len())
            .saturating_add(
                self.unread
                    .as_ref()
                    .map_or(0, |(stdout, stderr)| stdout.len() + stderr.len()),
            )
    }

    fn snapshot(&self, id: &str) -> Value {
        json!({
            "task_id": id,
            "command": self.command,
            "status": self.status.as_str(),
            "exit_code": self.exit_code,
            "stdout": self.stdout,
            "stderr": self.stderr,
            "stdout_truncated": self.stdout_truncated,
            "stderr_truncated": self.stderr_truncated,
        })
    }

    fn summary(&self, id: &str) -> Value {
        json!({
            "task_id": id,
            "command": self.command,
            "status": self.status.as_str(),
            "exit_code": self.exit_code,
        })
    }
}

fn bounded_task_command(command: &str) -> String {
    if command.len() <= MAX_TASK_COMMAND_BYTES {
        return command.to_owned();
    }
    let mut end = MAX_TASK_COMMAND_BYTES;
    while !command.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}[…truncated…]", &command[..end])
}

impl Default for TaskTable {
    fn default() -> Self {
        Self::limited(TaskLimits::default())
    }
}

impl TaskTable {
    fn limited(limits: TaskLimits) -> Self {
        let (endings, endings_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            inner: std::sync::Mutex::new(TaskTableState::default()),
            seq: std::sync::atomic::AtomicU64::new(0),
            limits,
            endings,
            endings_rx: std::sync::Mutex::new(Some(endings_rx)),
            waiting: Default::default(),
            release: tokio::sync::Notify::new(),
            records: Default::default(),
            ending: Default::default(),
        }
    }

    fn is_ending(&self) -> bool {
        self.ending.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Ends every foreground wait, leaving its command running; false when none is waiting.
    fn send_to_background(&self) -> bool {
        let waiting = self.waiting.load(std::sync::atomic::Ordering::SeqCst) > 0;
        if waiting && self.attended() {
            self.release.notify_waiters();
            return true;
        }
        false
    }

    #[cfg(test)]
    fn with_limits(limits: TaskLimits) -> Self {
        Self::limited(limits)
    }

    fn take_endings(&self) -> Option<tokio::sync::mpsc::UnboundedReceiver<kernel::TaskEnd>> {
        self.endings_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    fn output_files(&self, id: &str) -> Option<sandbox::exec::OutputFiles> {
        let dir = self.records.get()?;
        Some(sandbox::exec::OutputFiles {
            stdout: dir.join(format!("{id}.out")),
            stderr: dir.join(format!("{id}.err")),
        })
    }

    /// Notes a command left running, so a later backend can find it again or say that it stopped.
    fn remember_running(
        &self,
        id: &str,
        intent_id: &str,
        backup: Option<&Value>,
        notify_every: Option<std::time::Duration>,
    ) {
        let Some(dir) = self.records.get() else {
            return;
        };
        let (command, pid, keep) = {
            let state = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(task) = state.active.get(id) else {
                return;
            };
            (task.command.clone(), task.proc.pid(), task.keep)
        };
        let record = json!({
            "id": id,
            "keep_running": keep,
            "command": command,
            "pid": pid,
            "started": pid.and_then(sandbox::exec::process_start),
            "intent_id": intent_id,
            "backup": backup,
            "notify_every": notify_every.map(|every| every.as_secs()),
        });
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        // Best effort: with no record the command still runs and reports; only a restart loses track of it.
        let _ = options
            .open(dir.join(format!("{id}.json")))
            .and_then(|mut file| {
                std::io::Write::write_all(&mut file, record.to_string().as_bytes())
            });
    }

    fn forget_running(&self, id: &str) {
        self.remove_records(id, &["json", "out", "err"]);
    }

    /// A command that ended stops being followed; its output files stay while it is still listed as recent,
    /// the oldest ended ones going first once they pass [`KEPT_OUTPUT_BYTES`] together.
    fn stop_following(&self, id: &str) {
        self.remove_records(id, &["json"]);
        let Some(dir) = self.records.get() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        // Only ended commands' output: a running one still has its record beside it.
        let mut ended: Vec<(std::time::SystemTime, u64, std::path::PathBuf)> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "out" || extension == "err")
                    && !path.with_extension("json").exists()
            })
            .filter_map(|path| {
                let meta = path.metadata().ok()?;
                Some((meta.modified().ok()?, meta.len(), path))
            })
            .collect();
        ended.sort();
        let mut total: u64 = ended.iter().map(|(_, size, _)| size).sum();
        for (_, size, path) in ended {
            if total <= KEPT_OUTPUT_BYTES {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total -= size;
            }
        }
    }

    fn remove_records(&self, id: &str, extensions: &[&str]) {
        let Some(dir) = self.records.get() else {
            return;
        };
        for extension in extensions {
            let _ = std::fs::remove_file(dir.join(format!("{id}.{extension}")));
        }
    }

    /// Picks up what an earlier backend left in this chat's folder. One path for a crash and a normal
    /// stop: a command still alive is followed to its end, and one that is gone is reported now.
    fn resume_running(self: &Arc<Self>, dir: std::path::PathBuf, sbx: Arc<WorkspaceSandbox>) {
        // Without the folder, commands use pipes as before and are simply not tracked across a restart.
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let _ = self.records.set(dir.clone());
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                // Output kept for a command that ended under an earlier backend: no table lists it now.
                if !path.with_extension("json").exists() {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            let Some(record) = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            else {
                continue;
            };
            let Some(id) = record["id"].as_str().map(str::to_owned) else {
                continue;
            };
            if let Some(number) = id.strip_prefix('t').and_then(|n| n.parse().ok()) {
                self.seq
                    .fetch_max(number, std::sync::atomic::Ordering::Relaxed);
            }
            let pid = record["pid"].as_u64().map(|pid| pid as u32);
            let started = record["started"].as_str().unwrap_or_default();
            let alive = pid.and_then(sandbox::exec::process_start).as_deref() == Some(started)
                && !started.is_empty();
            let output = self.output_files(&id).filter(|files| files.stdout.exists());
            // With no process to watch, this ends at once, once what it wrote has been read.
            let proc =
                sandbox::exec::BgProc::found_again(pid.unwrap_or(0), started, output.as_ref());
            let done = proc.done_receiver();
            let command = record["command"].as_str().unwrap_or_default().to_owned();
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .active
                .insert(
                    id.clone(),
                    TaskEntry {
                        proc,
                        command,
                        read: (0, 0),
                        keep: record["keep_running"] == true,
                        handed_over: false,
                    },
                );
            tokio::spawn(report_task_end(
                Arc::downgrade(self),
                done,
                sbx.clone(),
                TaskReport {
                    id,
                    intent_id: record["intent_id"].as_str().unwrap_or_default().to_owned(),
                    backup: Some(record["backup"].clone()).filter(|backup| !backup.is_null()),
                    notify_every: record["notify_every"]
                        .as_u64()
                        .map(std::time::Duration::from_secs),
                    origin: match alive {
                        true => TaskOrigin::FoundRunning,
                        false => TaskOrigin::FoundStopped,
                    },
                },
            ));
        }
    }

    /// Whether a chat is listening, so a command left running will be heard ending.
    fn attended(&self) -> bool {
        self.endings_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
    }

    /// What a task printed since the last read, or all of it when `full`, moving the read position.
    fn read(&self, id: &str, full: bool) -> Option<Value> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.prune_recent_locked(&mut state, std::time::Instant::now());
        if let Some(task) = state.active.get_mut(id) {
            let from = if full { (0, 0) } else { task.read };
            let (stdout, stderr, read) = task.proc.output_since(from);
            task.read = read;
            // The buffer marks the part it no longer holds; the file still has it.
            let dropped = [&stdout, &stderr]
                .iter()
                .any(|text| text.contains("bytes of output dropped"));
            let mut snapshot = json!({
                "task_id": id,
                "command": task.command,
                "status": if task.proc.is_running() { "running" } else { "exited" },
                "exit_code": task.proc.exit_code(),
                "stdout": stdout,
                "stderr": stderr,
            });
            self.name_full_output(id, &mut snapshot, dropped);
            return Some(snapshot);
        }
        let task = state.recent.get_mut(id)?;
        let before = task.retained_bytes();
        let mut snapshot = task.snapshot(id);
        if !full {
            if let Some((stdout, stderr)) = &task.unread {
                snapshot["stdout"] = json!(stdout);
                snapshot["stderr"] = json!(stderr);
            }
            task.unread = Some(Default::default());
        }
        let released = before.saturating_sub(task.retained_bytes());
        state.recent_bytes = state.recent_bytes.saturating_sub(released);
        state.recent_lru.retain(|candidate| candidate != id);
        state.recent_lru.push_back(id.to_owned());
        let dropped = snapshot["stdout_truncated"] == true || snapshot["stderr_truncated"] == true;
        self.name_full_output(id, &mut snapshot, dropped);
        Some(snapshot)
    }

    /// Where a task's whole output is kept, named when part of it was left out, so `read` can page through it.
    fn name_full_output(&self, id: &str, snapshot: &mut Value, dropped: bool) {
        let Some(files) = self.output_files(id).filter(|_| dropped) else {
            return;
        };
        snapshot["full_output"] = json!({
            "stdout": files.stdout,
            "stderr": files.stderr,
            "note": "Part of this output was left out above. These files hold it, at most its latest 64 MB each: read them, page by page.",
        });
    }

    /// Whether a task has ended or printed `until` (or, with no `until`, anything) since the last read.
    fn has_news(&self, id: &str, until: Option<&str>) -> bool {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(task) = state.active.get(id) else {
            return true;
        };
        if !task.proc.is_running() {
            return true;
        }
        // A ready line may already be in what the first return showed, so `until` searches everything held.
        match until {
            Some(text) => {
                let (stdout, stderr, _) = task.proc.output_since((0, 0));
                stdout.contains(text) || stderr.contains(text)
            }
            None => task.proc.output_since(task.read).2 != task.read,
        }
    }

    fn reserve(self: &Arc<Self>, command: &str) -> Result<TaskReservation, String> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.prune_recent_locked(&mut state, std::time::Instant::now());
        let active = state.reservations.len().saturating_add(state.active.len());
        if active >= self.limits.max_active {
            return Err(format!(
                "shell task limit reached ({}/{} active); wait for a running command or stop it \
                 with task.control op=kill",
                active, self.limits.max_active
            ));
        }
        let n = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let id = format!("t{n}");
        state
            .reservations
            .insert(id.clone(), bounded_task_command(command));
        drop(state);
        Ok(TaskReservation {
            tasks: self.clone(),
            id: Some(id),
        })
    }

    fn attach(&self, id: &str, proc: sandbox::exec::BgProc) -> Result<(), sandbox::exec::BgProc> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(command) = state.reservations.remove(id) else {
            return Err(proc);
        };
        state.active.insert(
            id.to_owned(),
            TaskEntry {
                proc,
                command,
                read: (0, 0),
                keep: false,
                handed_over: false,
            },
        );
        Ok(())
    }

    /// Mark a task as left running because its foreground wait ran out.
    fn hand_over(&self, id: &str) {
        if let Some(task) = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .get_mut(id)
        {
            task.handed_over = true;
        }
    }

    /// Mark a task to outlive this chat closing, until it is stopped.
    fn keep(&self, id: &str) {
        if let Some(task) = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .get_mut(id)
        {
            task.keep = true;
        }
    }

    /// The chat is ending, by its viewer or a backend stop: an ordinary task stops with it, a kept one runs on.
    fn end_chat(&self) {
        self.ending.store(true, std::sync::atomic::Ordering::SeqCst);
        let state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for task in state.active.values() {
            if task.keep {
                task.proc.release();
            } else if task.proc.is_running() {
                task.proc.kill();
            }
        }
    }

    fn release_reservation(&self, id: &str) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reservations
            .remove(id);
    }

    fn prune_recent_locked(&self, state: &mut TaskTableState, now: std::time::Instant) {
        let expired: Vec<String> = state
            .recent
            .iter()
            .filter(|(_, task)| {
                now.saturating_duration_since(task.finished_at) >= self.limits.recent_ttl
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            if let Some(task) = state.recent.remove(id) {
                state.recent_bytes = state.recent_bytes.saturating_sub(task.retained_bytes());
                self.forget_running(id);
            }
        }
        state
            .recent_lru
            .retain(|id| !expired.iter().any(|expired| expired == id));
    }

    fn evict_recent_locked(&self, state: &mut TaskTableState) {
        while state.recent.len() > self.limits.max_recent
            || state.recent_bytes > self.limits.max_recent_bytes
        {
            let Some(id) = state.recent_lru.pop_front() else {
                break;
            };
            if let Some(task) = state.recent.remove(&id) {
                state.recent_bytes = state.recent_bytes.saturating_sub(task.retained_bytes());
                self.forget_running(&id);
            }
        }
    }

    /// A command's end, moved from running to recent under one lock, so a read never finds it in neither.
    /// Gives back its command, exit code, stdout and stderr for the note that announces it.
    fn finish(&self, id: &str) -> Option<(String, Option<i32>, String, String)> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = state.active.remove(id)?;
        let task = CompletedTask::capture(entry, TerminalTaskStatus::Exited);
        let ended = (
            task.command.clone(),
            task.exit_code,
            task.stdout.clone(),
            task.stderr.clone(),
        );
        self.remember_locked(&mut state, id.to_owned(), task);
        Some(ended)
    }

    fn remember(&self, id: String, task: CompletedTask) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.remember_locked(&mut state, id, task);
    }

    fn remember_locked(&self, state: &mut TaskTableState, id: String, task: CompletedTask) {
        self.prune_recent_locked(state, std::time::Instant::now());
        if self.limits.max_recent == 0 || task.retained_bytes() > self.limits.max_recent_bytes {
            return;
        }
        if let Some(previous) = state.recent.insert(id.clone(), task) {
            state.recent_bytes = state.recent_bytes.saturating_sub(previous.retained_bytes());
            state.recent_lru.retain(|candidate| candidate != &id);
        }
        state.recent_bytes = state.recent_bytes.saturating_add(
            state
                .recent
                .get(&id)
                .map(CompletedTask::retained_bytes)
                .unwrap_or_default(),
        );
        state.recent_lru.push_back(id);
        self.evict_recent_locked(state);
    }

    /// Types into a running task's terminal.
    fn type_into(&self, id: &str, bytes: &[u8]) -> Result<(), String> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .active
            .get(id)
            .ok_or_else(|| format!("no running task '{id}'"))?
            .proc
            .write_terminal(bytes)
    }

    /// Kill a task's process group; returns false if the id is unknown.
    fn kill(&self, id: &str) -> bool {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match state.active.get(id) {
            Some(t) => {
                t.proc.kill();
                true
            }
            None => false,
        }
    }

    fn is_active(&self, id: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .contains_key(id)
    }
    /// One-line summaries of every task (for `task.list` / status).
    fn list(&self) -> Vec<Value> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.prune_recent_locked(&mut state, std::time::Instant::now());
        let mut out: Vec<Value> = state
            .active
            .iter()
            .map(|(id, t)| {
                json!({
                    "task_id": id,
                    "command": t.command,
                    "status": if t.proc.is_running() { "running" } else { "exited" },
                    "exit_code": t.proc.exit_code(),
                })
            })
            .collect();
        out.extend(state.recent.iter().map(|(id, task)| task.summary(id)));
        out.sort_by(|a, b| a["task_id"].as_str().cmp(&b["task_id"].as_str()));
        out
    }
    /// Await a registered task up to `dur` (without holding the table lock across
    /// the await — clone the completion receiver out first). Returns true if it
    /// finished in time. Unknown id → false.
    async fn wait_until(&self, id: &str, dur: std::time::Duration) -> bool {
        let rx = {
            let state = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match state.active.get(id) {
                Some(t) => t.proc.done_receiver(),
                None => return false,
            }
        };
        sandbox::exec::wait_done(rx, dur).await
    }

    /// Output after a position, or after the model's last read, leaving that read where it is.
    fn output_after(
        &self,
        id: &str,
        from: Option<(u64, u64)>,
    ) -> Option<(String, String, (u64, u64))> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .get(id)
            .map(|task| task.proc.output_since(from.unwrap_or(task.read)))
    }

    fn done_receiver(&self, id: &str) -> Option<tokio::sync::watch::Receiver<bool>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .get(id)
            .map(|task| task.proc.done_receiver())
    }

    /// Live resolver-failure flag and captured-byte count, or `None` if the id is
    /// no longer active. Both reads are synchronous, so the table lock is never
    /// held across an await.
    fn net_progress(&self, id: &str) -> Option<(bool, u64)> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let task = state.active.get(id)?;
        Some((task.proc.network_denial_seen(), task.proc.bytes_seen()))
    }

    /// Await a task, but under a net-denying sandbox also watch it while it runs.
    ///
    /// A resolver failure alone is not enough to stop a command: a build that
    /// logs one failed optional fetch and keeps working would be destroyed by a
    /// grant prompt it never needed. So a marker only opens a grace window, and
    /// the verdict is what happens next — output means progress and the command
    /// is left alone, silence means it is sitting in a retry backoff that will
    /// consume the whole deadline for nothing.
    async fn watch_until(
        &self,
        id: &str,
        dur: std::time::Duration,
        watch_network: bool,
    ) -> ShellWait {
        if !watch_network {
            return match self.wait_until(id, dur).await {
                true => ShellWait::Finished,
                false => ShellWait::Deadline,
            };
        }
        let started = std::time::Instant::now();
        let mut stalled: Option<(std::time::Instant, u64)> = None;
        loop {
            let remaining = dur.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return ShellWait::Deadline;
            }
            if self.wait_until(id, NET_DENIAL_POLL.min(remaining)).await {
                return ShellWait::Finished;
            }
            let Some((seen, bytes)) = self.net_progress(id) else {
                return ShellWait::Deadline;
            };
            if !seen {
                continue;
            }
            match stalled {
                Some((since, at)) if at == bytes => {
                    if since.elapsed() >= NET_DENIAL_GRACE {
                        return ShellWait::NetStalled;
                    }
                }
                _ => stalled = Some((std::time::Instant::now(), bytes)),
            }
        }
    }

    /// Transfer ownership out without holding the table lock across a wait.
    fn take(&self, id: &str) -> Option<TaskEntry> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .remove(id)
    }

    /// Cancellation-safe synchronous cleanup. Sending SIGKILL happens before
    /// the execution future returns from `Drop`, and therefore before the
    /// kernel can release its mutation lease.
    fn cancel_and_remove(&self, id: &str) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.reservations.remove(id);
        if let Some(entry) = state.active.get(id) {
            entry.proc.kill();
        }
        state.active.remove(id);
    }

    fn remove_recent(&self, id: &str) -> bool {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.prune_recent_locked(&mut state, std::time::Instant::now());
        let Some(task) = state.recent.remove(id) else {
            return false;
        };
        state.recent_bytes = state.recent_bytes.saturating_sub(task.retained_bytes());
        state.recent_lru.retain(|candidate| candidate != id);
        self.forget_running(id);
        true
    }

    /// Structured task list for surfaces (the TUI status line / `/tasks`).
    fn info(&self) -> Vec<kernel::BackgroundTask> {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out: Vec<kernel::BackgroundTask> = state
            .active
            .iter()
            .map(|(id, t)| kernel::BackgroundTask {
                id: id.clone(),
                command: t.command.clone(),
                running: t.proc.is_running(),
                handed_over: t.handed_over,
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Kill every still-running task the chat did not let run on, so nothing is left running unseen.
    fn kill_all(&self) {
        let state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for t in state.active.values() {
            if t.proc.is_running() && !t.proc.is_released() && !t.keep {
                t.proc.kill();
            }
        }
    }
}

/// Reserves one admission slot before process creation. Dropping a failed
/// spawn or panicked call releases the slot without leaving table metadata.
struct TaskReservation {
    tasks: Arc<TaskTable>,
    id: Option<String>,
}

impl TaskReservation {
    fn attach(
        mut self,
        proc: sandbox::exec::BgProc,
    ) -> Result<RegisteredTask, sandbox::exec::BgProc> {
        let id = self.id.take().expect("task reservation still owned");
        self.tasks.attach(&id, proc)?;
        Ok(RegisteredTask::new(self.tasks.clone(), id))
    }
}

impl Drop for TaskReservation {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.tasks.release_reservation(&id);
        }
    }
}

/// Owns one table registration across every await in `shell.exec`.
///
/// Normal completion transfers the entry out. Cancellation drops this guard,
/// which synchronously kills and unregisters the task before control returns to
/// the kernel and its durable mutation lease can be released.
struct RegisteredTask {
    tasks: Arc<TaskTable>,
    id: Option<String>,
}

impl RegisteredTask {
    fn new(tasks: Arc<TaskTable>, id: String) -> Self {
        Self {
            tasks,
            id: Some(id),
        }
    }

    fn id(&self) -> &str {
        self.id.as_deref().expect("registered task still owned")
    }

    fn take(&mut self) -> Option<(String, TaskEntry)> {
        let id = self.id.take()?;
        self.tasks.take(&id).map(|entry| (id, entry))
    }

    /// Leaves the command running: this guard no longer stops it when dropped.
    fn release(mut self) -> Option<String> {
        self.id.take()
    }
}

/// The end of what a command printed, as a note shows it. Empty when it printed nothing.
fn task_note_output(stderr: &str, stdout: &str) -> String {
    let mut output = String::new();
    for (name, text) in [("stderr", stderr), ("stdout", stdout)] {
        let text = model_view::clean_terminal(text);
        if !text.trim().is_empty() {
            let mut from = text.len().saturating_sub(TASK_NOTE_OUTPUT);
            while !text.is_char_boundary(from) {
                from += 1;
            }
            output.push_str(&format!("--- {name} ---\n{}\n", &text[from..]));
        }
    }
    output
}

/// Waits for a command left running to end, then files it and reports it to the chat.
/// Holds the table weakly: the table stopping every task when its chat ends must still happen.
async fn report_task_end(
    tasks: std::sync::Weak<TaskTable>,
    mut done: tokio::sync::watch::Receiver<bool>,
    sbx: Arc<WorkspaceSandbox>,
    report: TaskReport,
) {
    let TaskReport {
        id,
        intent_id,
        backup,
        notify_every,
        origin,
    } = report;
    if let Some(every) = notify_every {
        let mut from = None;
        let mut elapsed = 0;
        let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        loop {
            tokio::select! {
                _ = done.wait_for(|finished| *finished) => break,
                _ = ticks.tick() => {}
            }
            elapsed += every.as_secs();
            let Some(tasks) = tasks.upgrade().filter(|tasks| !tasks.is_ending()) else {
                return;
            };
            let Some((stdout, stderr, read)) = tasks.output_after(&id, from) else {
                return;
            };
            from = Some(read);
            let output = task_note_output(&stderr, &stdout);
            // A quiet interval is skipped: every note costs a model turn, and status is one read away.
            if !output.is_empty() {
                let _ = tasks.endings.send(kernel::TaskEnd {
                    intent_id: intent_id.clone(),
                    result: None,
                    wake: true,
                    note: format!(
                        "[background command {id} still running, {elapsed}s in]\n{output}"
                    ),
                });
            }
        }
    }
    let _ = done.wait_for(|finished| *finished).await;
    // A table gone or ending means this chat ended, and its record stays for the chat to be told when reopened.
    let Some(tasks) = tasks.upgrade().filter(|tasks| !tasks.is_ending()) else {
        return;
    };
    tasks.stop_following(&id);
    let Some((command, exit_code, stdout, stderr)) = tasks.finish(&id) else {
        return;
    };
    let mut result = json!({"task_id": id, "command": command, "exit_code": exit_code});
    let exit = exit_code.map_or("no exit code, it was stopped".to_owned(), |code| {
        format!("exit code {code}")
    });
    let headline = match origin {
        TaskOrigin::Started => format!("[background command {id} finished, {exit}]"),
        TaskOrigin::FoundRunning => format!(
            "[background command {id} finished, exit code unknown: Medha restarted while it ran]"
        ),
        TaskOrigin::FoundStopped => format!(
            "[background command {id} is not running any more: it stopped when Medha last stopped or while Medha was down, so its work may be unfinished. Exit code unknown]"
        ),
    };
    let mut note = format!("{headline}\n$ {command}\n");
    note.push_str(&task_note_output(&stderr, &stdout));
    note.push_str(&format!(
        "Read everything it printed with task.output, task_id \"{id}\", full: true."
    ));
    let files = match backup {
        Some(backup) => {
            tokio::task::spawn_blocking(move || checkpoints::changed_since(&sbx, &backup))
                .await
                .unwrap_or_else(|error| Err(error.to_string()))
        }
        None => Ok(Vec::new()),
    };
    match files {
        Ok(files) => result["_checkpoint_files"] = json!(files),
        Err(error) => {
            result["_checkpoint_note"] = json!(format!(
                "The backup is kept, but undo cannot confirm what this command changed: {error}"
            ))
        }
    }
    let _ = tasks.endings.send(kernel::TaskEnd {
        intent_id,
        result: Some(result),
        // Opening an old chat must not start a paid turn on its own.
        wake: !matches!(origin, TaskOrigin::FoundStopped),
        note,
    });
}

impl Drop for RegisteredTask {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.tasks.cancel_and_remove(&id);
        }
    }
}

#[async_trait]
impl Tool for ShellExec {
    fn changed_files(&self, observation: &Observation) -> bool {
        if matches!(
            observation.status,
            kernel::ObsStatus::Denied
                | kernel::ObsStatus::Rejected
                | kernel::ObsStatus::SchemaInvalid
        ) || observation.payload["changed"] == false
            || observation.payload["status"] == "running"
        {
            return false;
        }
        // Read from the command line, so a reader that matched nothing, failed or timed out still wrote nothing.
        !observation.payload["command"]
            .as_str()
            .is_some_and(lanes::shell_only_reads)
    }
    /// A command that ran but exited nonzero, or was killed by a signal (no exit code), failed.
    fn failed(&self, observation: &Observation) -> bool {
        match observation.status {
            kernel::ObsStatus::Error => true,
            kernel::ObsStatus::Ok if observation.payload["status"] == "running" => false,
            kernel::ObsStatus::Ok => match observation.payload["exit_code"].as_i64() {
                Some(0) => false,
                Some(1) => !observation.payload["command"]
                    .as_str()
                    .is_some_and(lanes::found_nothing),
                _ => true,
            },
            _ => false,
        }
    }
    fn check_outbound(&self, args: &Value) -> Result<(), ToolError> {
        if !self.sbx.denies_network() || args["outside_sandbox"] == true || args["network"] == true
        {
            kernel::egress::peek("shell.network", args).map_err(ToolError::Security)?;
        }
        Ok(())
    }
    fn name(&self) -> &str {
        "shell.exec"
    }
    fn model_view(&self, payload: &Value) -> Option<String> {
        model_view::shell_run(payload)
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Shell
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::IrreversibleLocal
    }
    // A reader waits for no one; a command allowed past the workspace runs alone.
    fn mutation_key(&self, args: &Value) -> Option<String> {
        let whole = Some(kernel::write_lanes::WHOLE.to_string());
        let Ok(plan) = ShellPlan::parse(args, &self.sbx) else {
            return whole;
        };
        if plan.access.outside_sandbox || !plan.access.write_paths.is_empty() {
            return whole;
        }
        (!lanes::shell_only_reads(&plan.command)).then(|| lanes::tree(self.sbx.root()))
    }
    fn timeout(&self, _args: &Value) -> Option<std::time::Duration> {
        // Self-managed: `execute` owns a bounded foreground wait and does not
        // return from its timeout path until the killed process has settled.
        None
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Command line to run via the shell" },
                "network": {
                    "type": "boolean",
                    "description": "True if it needs the network (installs, git fetch). Asks approval if denied."
                },
                "workdir": {
                    "type": "string",
                    "description": "Working directory (default: the workspace). Outside directories request read access; add write_paths when modifying them."
                },
                "read_paths": {
                    "type": "array", "maxItems": 16, "items": { "type": "string" },
                    "description": "Existing absolute directories outside the workspace it needs to read. Requests sandbox access before running."
                },
                "write_paths": {
                    "type": "array", "maxItems": 16, "items": { "type": "string" },
                    "description": "Existing absolute directories outside the workspace it needs to write (also permits reads). Requests sandbox access before running."
                },
                "outside_sandbox": {
                    "type": "boolean",
                    "description": "Run this exact command once outside the OS sandbox; the user reviews every such run. Use it after a result reported sandbox_blocked with no narrower fix, or up front for a command that needs the user's own credentials or a local daemon, which the sandbox never opens: ssh, git push, docker, kubectl, cloud CLIs. Never set it speculatively for anything else."
                },
                "timeout_s": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": SHELL_TIMEOUT_MAX_SECS,
                    "description": "Seconds this call waits, at most 30. A command still running then keeps running in the background, not stopped; wait for it with task.output. Where background runs are refused, it is stopped then instead (default 300, max 600)."
                },
                "background": {
                    "type": "boolean",
                    "description": "Return at once with a task_id, for a server or watcher. You hear when it ends."
                },
                "keep_running": {
                    "type": "boolean",
                    "description": "With background: runs on after this chat closes, until task.control stops it."
                },
                "tty": {
                    "type": "boolean",
                    "description": "Give it a terminal; use task.control."
                },
                "notify_every": {
                    "type": "integer",
                    "description": "In the background, report new output every N seconds (min 60)."
                },
                "max_output": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Read only the last N bytes per stream."
                }
            },
            "required": ["command", "network"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let plan = ShellPlan::parse(args, &self.sbx)?;
        let attended = self.tasks.attended();
        let background = plan.background;
        let tty = plan.tty;
        if background && !attended {
            return Err(ToolError::Args(
                "background commands cannot keep running here: nothing would report their end. Run it \
                 in the foreground with timeout_s up to 600; for a server or watcher, bound it, for \
                 example `timeout 60 npm run dev`"
                    .into(),
            ));
        }
        if !self.sbx.denies_network() || plan.access.outside_sandbox || plan.access.network {
            kernel::egress::check("shell.network", args).map_err(ToolError::Security)?;
        }
        let missing = self
            .sbx
            .missing_execution_access(&plan.access)
            .map_err(ToolError::Args)?;
        if !missing.is_empty() {
            return Err(ToolError::Failed(
                "command access has not been approved; command was not run".into(),
            ));
        }
        let limit = match attended {
            true => SHELL_HANDOVER_SECS,
            false => SHELL_TIMEOUT_MAX_SECS,
        };
        let wait_note = plan
            .asked_timeout_s
            .or(plan.timeout_s)
            .filter(|asked| *asked > limit)
            .map(|asked| {
                format!("timeout_s {asked} is past the maximum: wait limit capped at {limit} s")
            });
        let command = plan.command;
        let timeout_s = match attended {
            true => plan.timeout_s.unwrap_or(SHELL_HANDOVER_SECS).min(limit),
            false => plan.timeout_s.unwrap_or(SHELL_TIMEOUT_SECS),
        };
        let workdir = plan.workdir;
        let deadline = std::time::Duration::from_secs(timeout_s);
        let mut env = shell_env();
        if lanes::shell_only_reads(&command) {
            env.push(lanes::git_read_env());
        }
        // An approved unsandboxed run acts as the user, so it may reach their key agent.
        if plan.access.outside_sandbox
            && let Ok(agent) = std::env::var("SSH_AUTH_SOCK")
        {
            env.push(("SSH_AUTH_SOCK".into(), agent));
        }
        let invocation = self
            .sbx
            .shell_invocation(&command, env, true)
            .with_working_dir(workdir.clone())
            .keeping_detached();
        // Reserve capacity before process creation. The reservation is
        // synchronous and RAII-owned, so rejection, spawn failure, panic, or
        // cancellation cannot leak a slot or briefly exceed the process cap.
        let reservation = self.tasks.reserve(&command).map_err(ToolError::Failed)?;
        // Spawn through the sandbox's execution backend (host or OS-native jail),
        // rooted at the workspace, as an owned task. `clear_env`
        // + the allowlist keep injected API keys out of the child so a command
        // can't exfiltrate them via `printenv`. The process is its own group
        // leader, so timeout, cancellation, or `task.kill` tears down the whole
        // tree.
        // A pipe dies with the backend, so a command meant to run on writes to files. A container has its own lifetime.
        let output = reservation
            .id
            .as_deref()
            .filter(|_| background && matches!(self.sbx.backend_label(), "host" | "native"))
            .and_then(|id| self.tasks.output_files(id));
        let started = std::time::Instant::now();
        let bg = match (tty, output) {
            (true, _) => invocation.spawn_with_terminal(),
            (false, Some(output)) => invocation.spawn_with_output(output),
            (false, None) => invocation.spawn_background(),
        }
        .map_err(|e| ToolError::Failed(e.to_string()))?;

        let mut registered = reservation.attach(bg).map_err(|proc| {
            proc.kill();
            ToolError::Failed("shell task reservation was lost before registration".into())
        })?;
        // Install the Drop guard before the first await. A dropped execute future
        // synchronously signals the registered process group before the kernel
        // can release its mutation lease.
        let denies_network = self.sbx.denies_network();
        let waited = match background {
            true => ShellWait::Deadline,
            false => {
                let _waiting = ForegroundWait::new(&self.tasks);
                tokio::select! {
                    waited = self.tasks.watch_until(registered.id(), deadline, denies_network) => waited,
                    () = self.tasks.release.notified() => ShellWait::Released,
                }
            }
        };
        // Stop waiting and let the model go on; a browser never ends, so it is still stopped.
        let stalled = matches!(waited, ShellWait::NetStalled);
        if !matches!(waited, ShellWait::Finished)
            && attended
            && (matches!(waited, ShellWait::Released) || !shell_hints::launches_browser(&command))
        {
            let id = registered.id().to_owned();
            let done = self.tasks.done_receiver(&id);
            let mut payload = self.tasks.read(&id, false).unwrap_or_default();
            payload["workdir"] = json!(sandbox::exec::plain_path(&workdir));
            if stalled {
                payload["sandbox_hint"] = json!(format!(
                    "It reported a name-resolution failure and has gone quiet, which may be useful work or a retry wait, so it was not stopped. {NETWORK_DISABLED_HINT} Stop this task with task.control before rerunning it."
                ));
            }
            payload["note"] = json!(match (background, stalled) {
                (true, _) => "Started in the background; you will be told when it ends. Go on with other work; task.output reads it, task.control stops it.".to_owned(),
                (false, true) => format!("Quiet for {}s after a failed name lookup, so it keeps going in the background; you will be told when it ends. task.output reads it, task.control stops it.", NET_DENIAL_GRACE.as_secs()),
                (false, false) => format!("Still running after {timeout_s}s, so it keeps going in the background; you will be told when it ends. task.output reads it, task.control stops it."),
            });
            if matches!(waited, ShellWait::Released) {
                payload["note"] = json!(
                    "The person sent this to the background; you will be told when it ends. Go on with other work; task.output reads it, task.control stops it."
                );
            }
            if plan.keep_running {
                payload["kept"] =
                    json!("It keeps running after this chat closes, until task.control stops it.");
            }
            let backup = (!lanes::shell_only_reads(&command))
                .then(|| checkpoints::backup(&self.sbx))
                .flatten();
            if let (Some(done), Some(id)) = (done, registered.release()) {
                if plan.keep_running {
                    self.tasks.keep(&id);
                }
                if !background && !matches!(waited, ShellWait::Released) {
                    self.tasks.hand_over(&id);
                }
                self.tasks.remember_running(
                    &id,
                    &kernel::call_id().unwrap_or_default(),
                    backup.as_ref(),
                    plan.notify_every,
                );
                tokio::spawn(report_task_end(
                    Arc::downgrade(&self.tasks),
                    done,
                    Arc::clone(&self.sbx),
                    TaskReport {
                        id,
                        intent_id: kernel::call_id().unwrap_or_default(),
                        backup,
                        notify_every: plan.notify_every,
                        origin: TaskOrigin::Started,
                    },
                ));
            }
            if let Some(note) = &wait_note {
                payload["wait_note"] = json!(note);
            }
            payload["wall_time_s"] = json!(wall_seconds(started));
            return Ok(payload);
        }
        self.tasks.forget_running(registered.id());
        if let ShellWait::Finished = waited {
            let (task_id, entry) = registered
                .take()
                .ok_or_else(|| ToolError::Failed("shell task ownership was lost".into()))?;
            let completed = CompletedTask::capture(entry, TerminalTaskStatus::Exited);
            let output = sandbox::ExecOutput {
                status: completed.exit_code,
                stdout: completed.stdout.as_bytes().to_vec(),
                stderr: completed.stderr.as_bytes().to_vec(),
                stdout_truncated: completed.stdout_truncated,
                stderr_truncated: completed.stderr_truncated,
            };
            let denied_paths = invocation.denied_paths(&output);
            let net_denied = sandbox::network_denial_signature(
                &completed.stdout,
                &completed.stderr,
                denies_network,
            );
            let sandbox_hint =
                network_disabled_hint(denies_network, &completed.stdout, &completed.stderr);
            let mut result = json!({
                "command": command,
                "workdir": sandbox::exec::plain_path(&workdir),
                "exit_code": completed.exit_code,
                "stdout": completed.stdout,
                "stderr": completed.stderr,
                "stdout_truncated": completed.stdout_truncated,
                "stderr_truncated": completed.stderr_truncated,
            });
            if let Some(hint) = sandbox_hint {
                result["sandbox_hint"] = Value::String(hint.to_string());
            }
            if let Some(limit) = args.get("max_output").and_then(Value::as_u64) {
                result["max_output"] = json!(limit);
                result["task_id"] = json!(task_id);
            }
            if net_denied {
                result[NET_DENIED] = Value::Bool(true);
            }
            if !denied_paths.is_empty() {
                result["denied_paths"] = json!(denied_paths);
            }
            let denied_filesystem = !net_denied
                && [&completed.stdout, &completed.stderr].iter().any(|text| {
                    let text = text.to_ascii_lowercase();
                    text.contains("operation not permitted")
                        || text.contains("permission denied")
                        || text.contains("blocked by sandbox")
                        || text.contains("uv_cwd")
                });
            if denied_filesystem {
                result["filesystem_hint"] = json!(
                    "The command may lack filesystem access. Use workdir for the intended directory and request needed directories in read_paths/write_paths before rerunning. A blocked read does not mean a file or program is missing. The command was not replayed; check for partial side effects first."
                );
            }
            if completed.exit_code != Some(0) {
                let output = format!("{}\n{}", completed.stdout, completed.stderr);
                if shell_hints::asked_on_terminal(&output) {
                    result["next_step"] = json!(shell_hints::TERMINAL_PROMPT);
                } else if invocation.jailed()
                    && let Some(next) =
                        shell_hints::private_home_folder(&command, &output, denied_filesystem)
                {
                    result["sandbox_blocked"] = json!(next);
                } else if invocation.jailed()
                    && (denied_filesystem || shell_hints::local_socket_refused(&output))
                    && let Some(next) =
                        shell_hints::sandbox_blocked(&command, &output, &denied_paths)
                {
                    result["sandbox_blocked"] = json!(next);
                }
            }
            self.tasks.remember(task_id, completed);
            if let Some(note) = &wait_note {
                result["wait_note"] = json!(note);
            }
            result["wall_time_s"] = json!(wall_seconds(started));
            return Ok(result);
        }

        // Stopped early or at the deadline: transfer ownership, kill the whole
        // tree, and wait for the child waiter to settle before returning. The
        // durable mutation lease remains held throughout this path.
        let (task_id, entry) = registered
            .take()
            .ok_or_else(|| ToolError::Failed("shell task ownership was lost".into()))?;
        entry.proc.kill();
        entry.proc.wait().await;
        let completed = CompletedTask::capture(
            entry,
            if stalled {
                TerminalTaskStatus::NetBlocked
            } else {
                TerminalTaskStatus::TimedOut
            },
        );
        let mut payload = json!({
            "command": command,
            "workdir": sandbox::exec::plain_path(&workdir),
            "exit_code": completed.exit_code,
            "stdout": completed.stdout,
            "stderr": completed.stderr,
            "stdout_truncated": completed.stdout_truncated,
            "stderr_truncated": completed.stderr_truncated,
        });
        if stalled {
            payload["error"] = json!(
                "stopped early: this command reported a name-resolution failure under a \
             network-denying sandbox and then made no further progress"
            );
            payload["net_blocked"] = Value::Bool(true);
        } else {
            payload["error"] = json!(format!(
                "shell command timed out after {timeout_s}s; process tree was stopped"
            ));
            payload["timed_out"] = Value::Bool(true);
            if shell_hints::launches_browser(&command) {
                payload["next_step"] = json!(shell_hints::BROWSER);
            }
        }
        // A timeout alone says nothing about networking. Only observed
        // failures carry a network hint; the kernel never replays a shell.
        if stalled {
            payload[NET_DENIED] = Value::Bool(true);
            payload["sandbox_hint"] = json!(NETWORK_DISABLED_HINT);
        }
        if let Some(note) = wait_note {
            payload["wait_note"] = json!(note);
        }
        payload["wall_time_s"] = json!(wall_seconds(started));
        self.tasks.remember(task_id, completed);
        Err(ToolError::Structured(payload))
    }

    async fn preview(&self, args: &Value) -> Option<String> {
        let plan = ShellPlan::parse(args, &self.sbx).ok()?;
        Some(format!(
            "Working directory: {}\n$ {}",
            sandbox::exec::plain_path(&plan.workdir).display(),
            plan.command
        ))
    }

    fn command_line(&self, args: &Value) -> Option<kernel::CommandLine> {
        let plan = ShellPlan::parse(args, &self.sbx).ok()?;
        Some(kernel::CommandLine {
            workdir: plan.workdir.display().to_string(),
            command: plan.command,
        })
    }
}

/// Kill every still-running task when the table (and thus the session's tool
/// registry) is dropped.
impl Drop for TaskTable {
    fn drop(&mut self) {
        self.kill_all();
    }
}

struct TaskOutput {
    tasks: Arc<TaskTable>,
}

/// Seconds a `task.output` call waits: as asked, else 30 with `until`, else none, never past its maximum.
fn task_wait_secs(args: &Value) -> u64 {
    let default = if args.get("until").and_then(Value::as_str).is_some() {
        TASK_WAIT_DEFAULT_SECS
    } else {
        0
    };
    args.get("wait_s")
        .and_then(Value::as_u64)
        .unwrap_or(default)
        .min(TASK_WAIT_MAX_SECS)
}

#[async_trait]
impl Tool for TaskOutput {
    fn name(&self) -> &str {
        "task.output"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Shell
    }
    fn description(&self) -> &str {
        "Read a shell task: its status and what it printed since your last read. Omit \
         `task_id` to list tasks. Use `until` to wait for a line such as a server's ready \
         message instead of sleeping."
    }
    fn model_view(&self, payload: &Value) -> Option<String> {
        model_view::shell_run(payload)
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string", "description": "Task id from shell.exec or task.output (omit to list all tasks)" },
                "full": { "type": "boolean", "description": "Everything it printed that is still held, not only what is new" },
                "wait_s": { "type": "integer", "minimum": 0, "maximum": TASK_WAIT_MAX_SECS, "description": "Wait up to this long for new output or the end" },
                "until": { "type": "string", "description": "Return as soon as this text is printed or the task ends (waits up to wait_s, or 30 seconds)" }
            }
        })
    }
    // The wait it was asked for bounds the call, so a long wait returns instead of failing at the default limit.
    fn timeout(&self, args: &Value) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(task_wait_secs(args)) + TOOL_TIMEOUT)
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let Some(id) = args.get("task_id").and_then(Value::as_str) else {
            return Ok(json!({ "tasks": self.tasks.list() }));
        };
        let until = args.get("until").and_then(Value::as_str);
        let wait = task_wait_secs(args);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait);
        while std::time::Instant::now() < deadline && !self.tasks.has_news(id, until) {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let mut read = self
            .tasks
            .read(id, args["full"] == true)
            .ok_or_else(|| ToolError::Failed(format!("no such task '{id}'")))?;
        // Read mid-run as a failure, a wait gets repeated; its end is announced, so other work can go on.
        if read["status"] == "running" {
            read["note"] = json!(
                "The command is still running. This is not an error. You are told when it ends, \
                 so carry on with other work rather than waiting again."
            );
        }
        Ok(read)
    }
}

/// Stopping and forgetting a task: one blast radius, one mutation rule, two
/// verbs that only differ in which table entry they touch.
struct TaskControl {
    tasks: Arc<TaskTable>,
}

#[async_trait]
impl Tool for TaskControl {
    fn name(&self) -> &str {
        "task.control"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Shell
    }
    fn description(&self) -> &str {
        "Controls a background shell task by id; use `task.output` to find one still running \
         and to read its output. `op: \"kill\"` stops it, SIGKILLing its whole process group. \
         `op: \"write\"` types `text` into its input as is, `op: \"submit\"` types `text` then \
         Enter (to answer a prompt), and `op: \"close\"` ends its input. `op: \"remove\"` \
         forgets a completed task and its retained output; a running task must be killed first."
    }
    fn blast_radius(&self) -> BlastRadius {
        // A local, expected action on a task this agent started — no approval nag.
        BlastRadius::ReversibleLocal
    }
    fn mutation_key(&self, _args: &Value) -> Option<String> {
        // A shell task holds the mutation lane until it settles. Requiring that
        // same lane before a kill could run would make the only escape path
        // wait behind the process it is supposed to stop.
        None
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["kill", "remove", "write", "submit", "close"] },
                "task_id": { "type": "string", "description": "Task id, from task.output" },
                "text": { "type": "string", "description": "What to type: write sends it as is, submit adds Enter. close ends the input." }
            },
            "required": ["op", "task_id"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let id = arg_str(args, "task_id")?;
        match args.get("op").and_then(Value::as_str) {
            Some("kill") => {
                if self.tasks.kill(&id) {
                    return Ok(json!({ "task_id": id, "killed": true }));
                }
                // A task that ended before the stop arrived is not an error: say so, with how it ended.
                let mut ended = self
                    .tasks
                    .read(&id, false)
                    .ok_or_else(|| ToolError::Failed(format!("no such task '{id}'")))?;
                ended["killed"] = json!(false);
                ended["status"] = json!("already_finished");
                ended["note"] = json!(
                    "It had already finished, so nothing was stopped; task.output reads its output."
                );
                Ok(ended)
            }
            Some(op @ ("write" | "submit" | "close")) => {
                let text = args.get("text").and_then(Value::as_str).unwrap_or_default();
                // Enter and end of input as each system's terminal sends them: a console takes CR and Ctrl+Z.
                let (enter, end) = if cfg!(windows) {
                    ("\r", "\u{1a}\r")
                } else {
                    ("\n", "\u{4}")
                };
                let typed = match op {
                    "write" => text.to_owned(),
                    "submit" => format!("{text}{enter}"),
                    _ => end.to_owned(),
                };
                self.tasks
                    .type_into(&id, typed.as_bytes())
                    .map_err(ToolError::Failed)?;
                Ok(json!({ "task_id": id, "typed": true }))
            }
            Some("remove") => {
                if self.tasks.remove_recent(&id) {
                    Ok(json!({ "task_id": id, "removed": true }))
                } else if self.tasks.is_active(&id) {
                    Err(ToolError::Failed(format!(
                        "task '{id}' is still running; stop it with op=kill before removing it"
                    )))
                } else {
                    Err(ToolError::Failed(format!("no such completed task '{id}'")))
                }
            }
            other => Err(ToolError::Args(format!(
                "task.control needs op = kill, remove, write, submit or close; got {}",
                other.unwrap_or("nothing")
            ))),
        }
    }
}

#[allow(dead_code)]
struct TaskList {
    tasks: Arc<TaskTable>,
}

#[async_trait]
impl Tool for TaskList {
    fn name(&self) -> &str {
        "task.list"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Shell
    }
    fn description(&self) -> &str {
        "List running foreground shell tasks and bounded recent terminal results."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }
    async fn execute(&self, _args: &Value) -> Result<Value, ToolError> {
        Ok(json!({ "tasks": self.tasks.list() }))
    }
}

struct MultiEdit {
    sbx: Arc<WorkspaceSandbox>,
    pins: PreviewPins,
    lsp: LspHandle,
    artifacts: Arc<dyn kernel::ArtifactStore>,
    shown: shown::ShownPages,
}

/// Apply a sequence of exact-substring replacements to `content`, in order (each
/// edit sees the previous one's result). All-or-nothing: if any edit's
/// `old_string` is missing — or ambiguous without `replace_all` — the whole
/// batch fails and nothing is returned, so a partial edit can never land.
/// Reject `old_string` values that corrupt files rather than edit them: an
/// empty needle matches *between every character* (so `replace` splices
/// `new_string` throughout), and `old == new` is a no-op that still writes and
/// burns a snapshot. Both must fail loudly, not "succeed".
fn validate_edit(old: &str, new: &str) -> Result<(), ToolError> {
    if old.is_empty() {
        return Err(ToolError::Failed(
            "old_string must not be empty (an empty match would insert new_string between every character)".into(),
        ));
    }
    if old == new {
        return Err(ToolError::Failed(
            "old_string and new_string are identical — nothing to change".into(),
        ));
    }
    Ok(())
}

fn missed(miss: edit_match::Miss, path: &str) -> String {
    match miss {
        edit_match::Miss::NotFound => format!(
            "old_string not found in {path}. No changes applied. Re-read the current file and \
             copy the text to change exactly; do not retry the same unmatched text."
        ),
        edit_match::Miss::Ambiguous(count) => format!(
            "old_string matches {count} places in {path}; pass replace_all or include more \
             surrounding lines so it matches one"
        ),
        edit_match::Miss::Mark => secret_marks::edit_refused(path),
    }
}

/// What follows a miss in the model's error: why its copy may be old, and the file's nearest lines.
fn miss_help(shown: &shown::ShownPages, help: edit_match::Help, why: Option<&str>) -> String {
    let mut out = String::new();
    if help.escaped {
        out.push_str(
            " old_string matches once its backslash-escaped quotes are written plainly: send \
             old_string and new_string again without the extra backslashes.",
        );
    }
    if let Some(why) = why {
        out.push_str(&format!(" {why}"));
    }
    if !help.regions.is_empty() {
        out.push_str(" The nearest current lines, numbered as a read shows them:");
        for (start, lines) in help.regions {
            out.push('\n');
            for (i, line) in lines.iter().enumerate() {
                out.push_str(&format!("\n{}|{line}", start + i as u64));
            }
            shown.remember(start, lines);
        }
        out.push_str("\n\nCopy from these lines without their `N|` numbers.");
    }
    out
}

/// The notes one edit result carries: a loose match, then how any edit landed.
fn edit_note(loose: bool, notes: &[&str]) -> Option<String> {
    let all: Vec<&str> = loose
        .then_some(edit_match::LOOSE_NOTE)
        .into_iter()
        .chain(notes.iter().copied())
        .collect();
    (!all.is_empty()).then(|| all.join(" "))
}

/// The edited text, whether any edit needed a loose match, and any notes on how edits landed.
type Edited = (String, bool, Vec<&'static str>);

fn apply_edits(content: &str, edits: &[Value]) -> Result<Edited, ToolError> {
    apply_edits_inner(content, edits).map_err(|(err, _)| batch_failed(err, ""))
}

fn batch_failed(err: ToolError, help: &str) -> ToolError {
    ToolError::Failed(format!(
        "{err}. Entire batch aborted; no edits applied. Re-read the current file, correct the failing edit, and resubmit all intended edits.{help}"
    ))
}

/// On a miss, the error also carries the `old_string` that missed.
fn apply_edits_inner(
    content: &str,
    edits: &[Value],
) -> Result<Edited, (ToolError, Option<String>)> {
    let mut cur = content.to_string();
    let mut loose = false;
    let mut notes = Vec::new();
    for (i, e) in edits.iter().enumerate() {
        let n = i + 1;
        let old = e.get("old_string").and_then(Value::as_str).ok_or_else(|| {
            (
                ToolError::Args(format!("edit #{n}: missing 'old_string'")),
                None,
            )
        })?;
        let new = e.get("new_string").and_then(Value::as_str).ok_or_else(|| {
            (
                ToolError::Args(format!("edit #{n}: missing 'new_string'")),
                None,
            )
        })?;
        validate_edit(old, new)
            .map_err(|err| (ToolError::Failed(format!("edit #{n}: {err}")), None))?;
        let replace_all = e
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let done = edit_match::replace(&cur, old, new, replace_all).map_err(|miss| match miss {
            edit_match::Miss::NotFound => (
                ToolError::Failed(format!("edit #{n}: old_string not found")),
                Some(old.to_string()),
            ),
            edit_match::Miss::Ambiguous(count) => (
                ToolError::Failed(format!(
                    "edit #{n}: old_string matches {count} places; pass replace_all or include \
                     more surrounding lines so it matches one"
                )),
                None,
            ),
            edit_match::Miss::Mark => (
                ToolError::Failed(format!(
                    "edit #{n}: {}",
                    secret_marks::edit_refused("the file")
                )),
                None,
            ),
        })?;
        loose |= done.loose;
        if let Some(note) = done.note.filter(|note| !notes.contains(note)) {
            notes.push(note);
        }
        cur = done.text;
    }
    Ok((cur, loose, notes))
}

#[async_trait]
impl Tool for MultiEdit {
    fn name(&self) -> &str {
        "edit"
    }
    fn model_view(&self, payload: &Value) -> Option<String> {
        model_view::file_change(payload)
    }
    fn icon(&self) -> &'static str {
        "❏"
    }
    fn description(&self) -> &str {
        "Apply several exact-substring edits to ONE file atomically, in order — one \
         snapshot, one write, one combined diff. All-or-nothing: if any edit's \
         `old_string` isn't found (or is ambiguous without `replace_all`), NOTHING is \
         written. Prefer this over multiple `edit` calls when changing several places \
         in the same file — it's cheaper and can't leave the file half-edited. Each edit \
         sees the result of the previous one."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::ReversibleLocal
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace-relative or absolute path" },
                "edits": {
                    "type": "array",
                    "description": "Edits applied in order; each sees the previous edit's result",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_string": { "type": "string", "description": "Exact text to replace" },
                            "new_string": { "type": "string", "description": "Replacement text" },
                            "replace_all": { "type": "boolean", "description": "Replace every occurrence (default false)" }
                        },
                        "required": ["old_string", "new_string"]
                    }
                }
            },
            "required": ["path", "edits"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let path = arg_str(args, "path")?;
        let edits = args
            .get("edits")
            .and_then(Value::as_array)
            .ok_or_else(|| ToolError::Args("expected array 'edits'".into()))?;
        if edits.is_empty() {
            return Err(ToolError::Args("'edits' is empty".into()));
        }
        // Resolve/authorise first, then serialize on the canonical physical
        // target so raw aliases converge on one read-modify-write lane.
        let guard = self
            .sbx
            .path_guard(&path)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let inspection = self
            .sbx
            .inspect_guarded(&guard)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let content = String::from_utf8(
            inspection
                .bytes
                .clone()
                .ok_or_else(|| ToolError::Failed(format!("{path} does not exist")))?,
        )
        .map_err(|_| ToolError::Failed(format!("{path} is not valid UTF-8")))?;
        self.pins.check(args, &path, &inspection.state)?;
        let (updated, loose, notes) =
            apply_edits_inner(&content, edits).map_err(|(err, old)| {
                let help = old.map(|old| {
                    let why =
                        self.shown
                            .revisions
                            .stale(guard.resolved(), &inspection.state, &content);
                    miss_help(&self.shown, edit_match::help(&content, &old), why)
                });
                batch_failed(err, &help.unwrap_or_default())
            })?;
        let note = edit_note(loose, &notes);
        if updated == content {
            return Ok(
                json!({ "path": path, "edits_applied": 0, "old": content, "new": updated, "note": note }),
            );
        }
        protected_writes::check(&self.sbx, guard.resolved(), &path, &inspection, &updated)?;
        let baseline = pre_edit_lsp(&self.lsp, &self.sbx, &path, &content).await;
        let known = self
            .shown
            .revisions
            .permits(guard.resolved(), &inspection.state);
        let snapshot = file_checks::commit(&self.sbx, &guard, &updated, &inspection.state).await?;
        if known {
            self.shown.revisions.written(guard.resolved(), &updated);
        }
        let diff = make_diff(&path, &content, &updated);
        let mut out = json!({
            "path": path,
            "edits_applied": edits.len(),
            "diff": diff,
            "old": content,
            "new": updated,
            "snapshot": snapshot
        });
        file_checks::annotate(&mut out, &path, &content, &updated);
        outputs::attach(&mut out, &self.sbx, guard.resolved(), &updated).await;
        if let Some(note) = note {
            out["note"] = json!(note);
        }
        if let Some(report) = post_edit_lsp(
            &self.lsp,
            &self.sbx,
            &self.artifacts,
            &path,
            &updated,
            baseline,
        )
        .await
        {
            out["lsp"] = report;
        }
        Ok(out)
    }

    async fn preview(&self, args: &Value) -> Option<String> {
        let path = args.get("path")?.as_str()?;
        let edits = args.get("edits")?.as_array()?;
        // Never prompts — see `edit`'s preview.
        let inspection = self.sbx.inspect_if_permitted(path).await.ok()??;
        self.pins.pin(args, &inspection.state);
        let content = String::from_utf8(inspection.bytes.unwrap_or_default()).ok()?;
        match apply_edits(&content, edits) {
            Ok((updated, ..)) => Some(cap_preview(&make_diff(path, &content, &updated))),
            Err(e) => Some(format!("({e} — this edit batch would fail)")),
        }
    }
}

struct Git {
    sbx: Arc<WorkspaceSandbox>,
}

impl Git {
    /// Whether this call only inspects the repository.
    fn reads(&self, args: &Value) -> bool {
        let sub = args.get("subcommand").and_then(Value::as_str);
        sub.is_some_and(|sub| lanes::GIT_READS.contains(&sub))
    }
}

/// Reject an argument that could be mistaken for a git flag (leading `-`).
/// User-supplied revs/paths are passed as plain argv (no shell), and paths go
/// after `--`, so this closes the only remaining flag-injection gap.
fn safe_git_arg(s: &str) -> Result<&str, ToolError> {
    if s.starts_with('-') {
        return Err(ToolError::Args(format!(
            "invalid git argument '{s}' (must not start with '-')"
        )));
    }
    Ok(s)
}

#[async_trait]
impl Tool for Git {
    fn name(&self) -> &str {
        "git"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Vcs
    }
    fn description(&self) -> &str {
        "Git as a structured tool. Read-only inspection — `status`, `diff`, `log`, \
         `blame`, `show` — plus `add` and `commit` (which are approval-gated). Use this \
         instead of `shell.exec` for git: reads never mutate the repo, and writes go \
         through the human gate. Branches/pushes/rebases are intentionally out of scope \
         — use `shell.exec` for those."
    }
    fn blast_radius(&self) -> BlastRadius {
        // Mixed: reads are READ, commit/add stage/record changes. Report the max
        // (a commit is reversible via git). Policy gates the mutating subcommands.
        BlastRadius::ReversibleLocal
    }
    fn call_radius(&self, args: &Value) -> BlastRadius {
        match self.reads(args) {
            true => BlastRadius::Read,
            false => self.blast_radius(),
        }
    }
    fn mutation_key(&self, args: &Value) -> Option<String> {
        (!self.reads(args)).then(|| lanes::tree(self.sbx.root()))
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "subcommand": { "type": "string", "enum": ["status","diff","log","blame","show","add","commit"], "description": "Which git command (add/commit are approval-gated)" },
                "path": { "type": "string", "description": "Limit to this file/dir (diff/log/blame); what to stage (add, default '.')" },
                "rev": { "type": "string", "description": "Revision/ref for diff/show/log (e.g. HEAD, a branch, a SHA)" },
                "staged": { "type": "boolean", "description": "diff: show staged changes (--staged)" },
                "max_count": { "type": "integer", "description": "log: number of commits (default 20)" },
                "message": { "type": "string", "description": "commit: the commit message (required for commit)" },
                "all": { "type": "boolean", "description": "commit: stage all tracked changes first (-a)" }
            },
            "required": ["subcommand"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let sub = arg_str(args, "subcommand")?;
        let path = args.get("path").and_then(Value::as_str);
        let rev = args.get("rev").and_then(Value::as_str);
        let mut ga: Vec<String> = Vec::new();
        match sub.as_str() {
            "status" => ga.extend(["status".into(), "--short".into(), "--branch".into()]),
            "diff" => {
                ga.push("diff".into());
                if args.get("staged").and_then(Value::as_bool).unwrap_or(false) {
                    ga.push("--staged".into());
                }
                if let Some(r) = rev {
                    ga.push(safe_git_arg(r)?.into());
                }
            }
            "log" => {
                let n = args.get("max_count").and_then(Value::as_u64).unwrap_or(20);
                ga.extend(["log".into(), "--oneline".into(), "-n".into(), n.to_string()]);
                if let Some(r) = rev {
                    ga.push(safe_git_arg(r)?.into());
                }
            }
            "blame" => {
                path.ok_or_else(|| ToolError::Args("blame requires 'path'".into()))?;
                ga.push("blame".into());
            }
            "show" => {
                ga.extend([
                    "show".into(),
                    "--stat".into(),
                    safe_git_arg(rev.unwrap_or("HEAD"))?.into(),
                ]);
            }
            "add" => ga.push("add".into()),
            "commit" => {
                let msg = arg_str(args, "message")
                    .map_err(|_| ToolError::Args("commit requires 'message'".into()))?;
                ga.push("commit".into());
                if args.get("all").and_then(Value::as_bool).unwrap_or(false) {
                    ga.push("-a".into());
                }
                // `-m <msg>` — msg is the value consumed by -m, so a leading '-' is
                // harmless; passed as its own argv element (no shell).
                ga.push("-m".into());
                ga.push(msg);
            }
            other => return Err(ToolError::Args(format!("unknown git subcommand '{other}'"))),
        }
        // User paths go after `--` so they can never be read as flags.
        if matches!(sub.as_str(), "diff" | "log" | "blame")
            && let Some(p) = path
        {
            ga.push("--".into());
            ga.push(safe_git_arg(p)?.into());
        }
        if sub == "add" {
            ga.push("--".into());
            ga.push(safe_git_arg(path.unwrap_or("."))?.into());
        }
        let root = self.sbx.root().to_path_buf();
        ga = tokio::task::spawn_blocking(move || git_safety::arguments(&root, &ga))
            .await
            .map_err(|error| ToolError::Failed(error.to_string()))?
            .map_err(ToolError::Failed)?;
        let env = git_safety::environment()
            .into_iter()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect();
        let output = self
            .sbx
            .exec("git", &ga, env, true)
            .await
            .map_err(|e| ToolError::Failed(format!("failed to run git: {e}")))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        // Cap large output (a long log/diff) so it doesn't flood context — with
        // an explicit marker so a capped diff is never mistaken for a complete one.
        let total_lines = stdout.lines().count();
        let mut capped: String = stdout.lines().take(400).collect::<Vec<_>>().join("\n");
        if total_lines > 400 {
            capped.push_str(&format!(
                "\n[truncated: showing first 400 of {total_lines} lines — scope with `path` or use shell.exec git for full output]"
            ));
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut result = json!({
            "subcommand": sub,
            "exit_code": output.status,
            "stdout": capped,
            "truncated": output.stdout_truncated || total_lines > 400,
            "stdout_truncated": output.stdout_truncated,
            "stderr": stderr,
            "stderr_truncated": output.stderr_truncated,
        });
        if sandbox::network_denial_signature(&stdout, &stderr, self.sbx.denies_network()) {
            result[NET_DENIED] = Value::Bool(true);
        }
        Ok(result)
    }

    async fn preview(&self, args: &Value) -> Option<String> {
        // Only the mutating subcommands reach the gate; show what will run.
        match args.get("subcommand").and_then(Value::as_str)? {
            "commit" => {
                let msg = args.get("message").and_then(Value::as_str).unwrap_or("");
                let all = if args.get("all").and_then(Value::as_bool).unwrap_or(false) {
                    " -a"
                } else {
                    ""
                };
                Some(format!("git commit{all} -m {msg:?}"))
            }
            "add" => Some(format!(
                "git add -- {}",
                args.get("path").and_then(Value::as_str).unwrap_or(".")
            )),
            _ => None,
        }
    }
}

struct Diagnostics {
    sbx: Arc<WorkspaceSandbox>,
}

/// A parser turning a checker's `(stdout, stderr)` into structured diagnostics.
/// Uniform signature so every toolchain plugs into the same runner.
type DiagParse = fn(&str, &str) -> Vec<Value>;

/// Parse `cargo check`/`cargo clippy --message-format=json` stdout into
/// structured diagnostics. Each stdout line is one JSON object; we keep
/// `compiler-message` errors and warnings, pulling the primary span for
/// file/line/column. Clippy reuses this — it emits the identical JSON shape.
fn cargo_diagnostics(stdout: &str, _stderr: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(msg) = v.get("message") else {
            continue;
        };
        let level = msg.get("level").and_then(Value::as_str).unwrap_or("");
        if !matches!(level, "error" | "warning") {
            continue;
        }
        let text = msg
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let code = msg
            .get("code")
            .and_then(|c| c.get("code"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let (file, line_no, col) = msg
            .get("spans")
            .and_then(Value::as_array)
            .and_then(|spans| {
                spans
                    .iter()
                    .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
                    .or_else(|| spans.first())
            })
            .map(|s| {
                (
                    s.get("file_name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    s.get("line_start").and_then(Value::as_u64).unwrap_or(0),
                    s.get("column_start").and_then(Value::as_u64).unwrap_or(0),
                )
            })
            .unwrap_or_default();
        out.push(json!({
            "severity": level, "file": file, "line": line_no, "column": col,
            "code": code, "message": text
        }));
    }
    out
}

/// The toolchains `diagnostics` knows how to check. Each maps to a FIXED set of
/// argument-free commands (see [`plan_checkers`]) — no user-supplied command
/// string ever runs (that would be an ungated `shell.exec` bypass).
#[derive(Clone, Copy, PartialEq)]
enum DiagLang {
    Rust,
    Go,
    Python,
    TypeScript,
    JavaScript,
    Cpp,
    JavaMaven,
    JavaGradle,
}

impl DiagLang {
    /// Stable id reported back to the model.
    fn id(self) -> &'static str {
        match self {
            DiagLang::Rust => "rust",
            DiagLang::Go => "go",
            DiagLang::Python => "python",
            DiagLang::TypeScript => "typescript",
            DiagLang::JavaScript => "javascript",
            DiagLang::Cpp => "cpp",
            DiagLang::JavaMaven | DiagLang::JavaGradle => "java",
        }
    }
}

/// True if any file directly under `root` has one of `exts` (shallow, no walk).
fn has_source_ext(root: &std::path::Path, exts: &[&str]) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.path()
            .extension()
            .and_then(|x| x.to_str())
            .map(|x| exts.contains(&x))
            .unwrap_or(false)
    })
}

/// Detect the toolchain from marker files at the workspace root. First match
/// wins, most-specific first (tsconfig before package.json; build files before a
/// bare source-extension scan).
fn detect_lang(root: &std::path::Path) -> Option<DiagLang> {
    let has = |f: &str| root.join(f).exists();
    if has("Cargo.toml") {
        Some(DiagLang::Rust)
    } else if has("go.mod") {
        Some(DiagLang::Go)
    } else if has("tsconfig.json") {
        Some(DiagLang::TypeScript)
    } else if has("package.json") {
        Some(DiagLang::JavaScript)
    } else if has("pom.xml") {
        Some(DiagLang::JavaMaven)
    } else if has("build.gradle") || has("build.gradle.kts") {
        Some(DiagLang::JavaGradle)
    } else if has("pyproject.toml")
        || has("ruff.toml")
        || has(".ruff.toml")
        || has("setup.py")
        || has("requirements.txt")
    {
        Some(DiagLang::Python)
    } else if has("CMakeLists.txt")
        || has_source_ext(root, &["cpp", "cc", "cxx", "hpp", "hh", "c", "h"])
    {
        Some(DiagLang::Cpp)
    } else {
        None
    }
}

/// One fixed checker invocation: a program, fixed args, a label, and a parser.
struct Checker {
    program: &'static str,
    args: &'static [&'static str],
    label: &'static str,
    parse: DiagParse,
}

/// The fixed command(s) to run for a language. Multiple entries run in sequence
/// and their diagnostics merge — e.g. Rust prefers `cargo clippy` (a superset of
/// `cargo check`) and falls back to `cargo check` when the clippy component is
/// absent; Go runs `go build` (compile errors) then `go vet` (lint warnings).
fn plan_checkers(lang: DiagLang) -> Vec<Checker> {
    match lang {
        DiagLang::Rust => {
            if program_on_path("cargo-clippy") {
                vec![Checker {
                    program: "cargo",
                    args: &["clippy", "--message-format=json", "--quiet"],
                    label: "cargo clippy",
                    parse: cargo_diagnostics,
                }]
            } else {
                vec![Checker {
                    program: "cargo",
                    args: &["check", "--message-format=json", "--quiet"],
                    label: "cargo check",
                    parse: cargo_diagnostics,
                }]
            }
        }
        DiagLang::Go => vec![
            Checker {
                program: "go",
                args: &["build", "./..."],
                label: "go build",
                parse: gobuild_diagnostics,
            },
            Checker {
                program: "go",
                args: &["vet", "./..."],
                label: "go vet",
                parse: govet_diagnostics,
            },
        ],
        DiagLang::Python => vec![Checker {
            program: "ruff",
            args: &["check", "--output-format=json", "."],
            label: "ruff",
            parse: ruff_diagnostics,
        }],
        DiagLang::TypeScript => vec![Checker {
            program: "npx",
            args: &["--no-install", "tsc", "--noEmit", "--pretty", "false"],
            label: "tsc",
            parse: tsc_diagnostics,
        }],
        DiagLang::JavaScript => vec![Checker {
            program: "npx",
            args: &["--no-install", "eslint", "--format", "json", "."],
            label: "eslint",
            parse: eslint_diagnostics,
        }],
        DiagLang::Cpp => vec![Checker {
            program: "cppcheck",
            args: &[
                "--enable=warning,style,performance,portability",
                "--quiet",
                "--template={file}:{line}:{column}:{severity}:{id}:{message}",
                ".",
            ],
            label: "cppcheck",
            parse: cppcheck_diagnostics,
        }],
        DiagLang::JavaMaven => vec![Checker {
            program: "mvn",
            args: &["-q", "-DskipTests", "compile"],
            label: "mvn compile",
            parse: java_diagnostics,
        }],
        DiagLang::JavaGradle => vec![Checker {
            program: "gradle",
            args: &["-q", "compileJava"],
            label: "gradle compileJava",
            parse: java_diagnostics,
        }],
    }
}

/// Shared Go parser: `file.go:line[:col]: message`, skipping `# package` headers.
/// `severity` is fixed per checker (build → error, vet → warning).
fn parse_go_stream(text: &str, severity: &str) -> Vec<Value> {
    let re = Regex::new(r"^(.+?\.go):(\d+):(?:(\d+):)?\s*(.*)$").unwrap();
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.starts_with('#') {
                return None;
            }
            let c = re.captures(l)?;
            Some(json!({
                "severity": severity,
                "file": &c[1],
                "line": c[2].parse::<u64>().unwrap_or(0),
                "column": c.get(3).and_then(|m| m.as_str().parse::<u64>().ok()).unwrap_or(0),
                "code": Value::Null,
                "message": &c[4],
            }))
        })
        .collect()
}

/// `go build ./...` compile errors (to stderr) → severity `error`.
fn gobuild_diagnostics(_stdout: &str, stderr: &str) -> Vec<Value> {
    parse_go_stream(stderr, "error")
}

/// `go vet ./...` findings (to stderr) → severity `warning`.
fn govet_diagnostics(_stdout: &str, stderr: &str) -> Vec<Value> {
    parse_go_stream(stderr, "warning")
}

/// Parse `eslint --format json`: `[{filePath, messages:[{line,column,severity,
/// ruleId,message}]}]`. ESLint severity 2 = error, 1 = warning.
fn eslint_diagnostics(stdout: &str, _stderr: &str) -> Vec<Value> {
    let Ok(files) = serde_json::from_str::<Vec<Value>>(stdout) else {
        return vec![];
    };
    let mut out = Vec::new();
    for f in &files {
        let path = f.get("filePath").and_then(Value::as_str).unwrap_or("");
        let Some(msgs) = f.get("messages").and_then(Value::as_array) else {
            continue;
        };
        for m in msgs {
            let severity = if m.get("severity").and_then(Value::as_u64) == Some(2) {
                "error"
            } else {
                "warning"
            };
            out.push(json!({
                "severity": severity,
                "file": path,
                "line": m.get("line").and_then(Value::as_u64).unwrap_or(0),
                "column": m.get("column").and_then(Value::as_u64).unwrap_or(0),
                "code": m.get("ruleId").and_then(Value::as_str),
                "message": m.get("message").and_then(Value::as_str).unwrap_or(""),
            }));
        }
    }
    out
}

/// Parse cppcheck's `{file}:{line}:{column}:{severity}:{id}:{message}` template
/// (emitted to stderr). cppcheck `error` → error; everything else → warning.
fn cppcheck_diagnostics(_stdout: &str, stderr: &str) -> Vec<Value> {
    stderr
        .lines()
        .filter_map(|l| {
            let parts: Vec<&str> = l.splitn(6, ':').collect();
            if parts.len() < 6 {
                return None;
            }
            let severity = if parts[3] == "error" {
                "error"
            } else {
                "warning"
            };
            Some(json!({
                "severity": severity,
                "file": parts[0],
                "line": parts[1].parse::<u64>().unwrap_or(0),
                "column": parts[2].parse::<u64>().unwrap_or(0),
                "code": parts[4],
                "message": parts[5].trim(),
            }))
        })
        .collect()
}

/// Parse javac-style diagnostics from Maven and Gradle output (either stream):
/// Maven `[ERROR] /path/File.java:[12,5] msg` and javac `/path/File.java:12:
/// error: msg`.
fn java_diagnostics(stdout: &str, stderr: &str) -> Vec<Value> {
    let mvn = Regex::new(r"^\[ERROR\]\s+(.+?\.java):\[(\d+),(\d+)\]\s+(.*)$").unwrap();
    let javac = Regex::new(r"^(.+?\.java):(\d+):\s*(error|warning):\s*(.*)$").unwrap();
    let mut out = Vec::new();
    for l in stdout.lines().chain(stderr.lines()) {
        let l = l.trim();
        if let Some(c) = mvn.captures(l) {
            out.push(json!({
                "severity": "error",
                "file": &c[1],
                "line": c[2].parse::<u64>().unwrap_or(0),
                "column": c[3].parse::<u64>().unwrap_or(0),
                "code": Value::Null,
                "message": &c[4],
            }));
        } else if let Some(c) = javac.captures(l) {
            out.push(json!({
                "severity": &c[3],
                "file": &c[1],
                "line": c[2].parse::<u64>().unwrap_or(0),
                "column": 0,
                "code": Value::Null,
                "message": &c[4],
            }));
        }
    }
    out
}

/// Parse `tsc --noEmit --pretty false` output lines:
/// `src/x.ts(12,5): error TS2322: Type '...' is not assignable ...`
fn tsc_diagnostics(stdout: &str, _stderr: &str) -> Vec<Value> {
    let re = Regex::new(r"^(.+?)\((\d+),(\d+)\):\s*(error|warning)\s+(TS\d+):\s*(.*)$").unwrap();
    stdout
        .lines()
        .filter_map(|l| {
            let c = re.captures(l.trim())?;
            Some(json!({
                "severity": &c[4],
                "file": &c[1],
                "line": c[2].parse::<u64>().unwrap_or(0),
                "column": c[3].parse::<u64>().unwrap_or(0),
                "code": &c[5],
                "message": &c[6],
            }))
        })
        .collect()
}

/// Parse `ruff check --output-format=json`: an array of
/// `{filename, location:{row,column}, code, message}`. Ruff emits lint findings
/// (no per-item severity), so all are reported as `warning`.
fn ruff_diagnostics(stdout: &str, _stderr: &str) -> Vec<Value> {
    let Ok(items) = serde_json::from_str::<Vec<Value>>(stdout) else {
        return vec![];
    };
    items
        .iter()
        .map(|it| {
            let loc = it.get("location");
            json!({
                "severity": "warning",
                "file": it.get("filename").and_then(Value::as_str).unwrap_or(""),
                "line": loc.and_then(|l| l.get("row")).and_then(Value::as_u64).unwrap_or(0),
                "column": loc.and_then(|l| l.get("column")).and_then(Value::as_u64).unwrap_or(0),
                "code": it.get("code").and_then(Value::as_str),
                "message": it.get("message").and_then(Value::as_str).unwrap_or(""),
            })
        })
        .collect()
}

#[async_trait]
impl Tool for Diagnostics {
    fn name(&self) -> &str {
        "diagnostics"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Diagnostic
    }
    fn description(&self) -> &str {
        "Get STRUCTURED compiler/linter diagnostics — {file, line, column, severity, \
         code, message} — for the workspace, instead of scraping raw build output. \
         Auto-detects the toolchain from project markers and runs the right checker(s): \
         Rust→`cargo clippy` (or `cargo check`), Go→`go build`+`go vet`, \
         Python→`ruff`, TypeScript→`tsc`, JavaScript→`eslint`, C/C++→`cppcheck`, \
         Java→`mvn`/`gradle` compile. Pass `language` to force one. Checkers not \
         installed are reported as skipped, never as a clean run. Build tools may \
         execute project-defined build scripts/plugins, so this action requires \
         approval.\n\
         \n\
         This is the whole-project check: use it when a change can affect the build beyond \
         the files you touched. For 'what did my edit just break in this file', prefer \
         `lsp` with `op: diagnostics`: it is per-file, instant, needs no approval, and already \
         runs automatically after every edit."
    }
    fn blast_radius(&self) -> BlastRadius {
        // Cargo/npm/Maven/Gradle and language plugins execute repository-owned
        // code and write caches/artifacts. Treating this as Read would bypass the
        // human gate and let an untrusted checkout exfiltrate secrets.
        BlastRadius::IrreversibleLocal
    }
    fn mutation_key(&self, _args: &Value) -> Option<String> {
        Some(lanes::tree(self.sbx.root()))
    }
    fn timeout(&self, _args: &Value) -> Option<std::time::Duration> {
        // A cold `cargo check`/`tsc`/`mvn` on a large workspace easily exceeds 60s.
        Some(std::time::Duration::from_secs(600)) // 10 min
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "language": {
                    "type": "string",
                    "enum": ["rust","go","python","typescript","javascript","cpp","java"],
                    "description": "Force a toolchain; omit to auto-detect from the workspace"
                }
            }
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let root = self.sbx.root();
        // Language is an ENUM, never a free command string — no shell.exec bypass.
        // Each variant maps to a FIXED command set (see `plan_checkers`).
        let lang = match args.get("language").and_then(Value::as_str) {
            Some("rust") | Some("rs") => Some(DiagLang::Rust),
            Some("go") | Some("golang") => Some(DiagLang::Go),
            Some("python") | Some("py") => Some(DiagLang::Python),
            Some("typescript") | Some("ts") => Some(DiagLang::TypeScript),
            Some("javascript") | Some("js") | Some("node") => Some(DiagLang::JavaScript),
            Some("cpp") | Some("c++") | Some("c") | Some("cc") => Some(DiagLang::Cpp),
            // Forced Java needs a build tool — pick whichever marker is present.
            Some("java") => {
                if root.join("pom.xml").exists() {
                    Some(DiagLang::JavaMaven)
                } else if root.join("build.gradle").exists()
                    || root.join("build.gradle.kts").exists()
                {
                    Some(DiagLang::JavaGradle)
                } else {
                    return Err(ToolError::Args(
                        "java forced but no pom.xml or build.gradle found".into(),
                    ));
                }
            }
            Some(other) => {
                return Err(ToolError::Args(format!(
                    "unknown language '{other}' (rust|go|python|typescript|javascript|cpp|java)"
                )));
            }
            None => detect_lang(root),
        };
        let Some(lang) = lang else {
            return Ok(json!({
                "supported": false,
                "note": "no supported project detected (looked for Cargo.toml, go.mod, tsconfig.json, package.json, pom.xml, build.gradle, pyproject.toml/ruff.toml/setup.py/requirements.txt, CMakeLists.txt or C/C++ sources). Pass `language`, or use shell.exec for another checker."
            }));
        };

        let mut diags: Vec<Value> = Vec::new();
        let mut ran: Vec<&str> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        let denies_network = self.sbx.denies_network();
        let mut net_denied = false;

        for c in plan_checkers(lang) {
            // Under a sandbox wrapper a missing checker surfaces as a wrapper
            // exec failure, not our spawn error — so check PATH up front to keep
            // the honest "not installed → skipped" report.
            if !program_on_path(c.program) {
                skipped.push(format!("{} ('{}' not on PATH)", c.label, c.program));
                continue;
            }
            let owned: Vec<String> = c.args.iter().map(|s| s.to_string()).collect();
            let output = match self.sbx.exec(c.program, &owned, shell_env(), true).await {
                Ok(o) => o,
                Err(e) => {
                    skipped.push(format!("{} ({e})", c.label));
                    continue;
                }
            };
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            net_denied |= sandbox::network_denial_signature(&stdout, &stderr, denies_network);
            if output.stdout_truncated || output.stderr_truncated {
                notes.push(format!(
                    "{} output exceeded the capture limit (stdout truncated: {}, stderr truncated: {}); diagnostics are a bounded tail",
                    c.label, output.stdout_truncated, output.stderr_truncated
                ));
            }
            let mut found = (c.parse)(&stdout, &stderr);
            // A non-zero exit with nothing parsed usually means the checker itself
            // failed (bad config, a missing sub-tool via npx) — surface stderr
            // rather than silently reporting a clean run.
            if found.is_empty() && output.status != Some(0) {
                let tail: Vec<&str> = stderr.lines().rev().take(6).collect();
                let tail: Vec<&str> = tail.into_iter().rev().collect();
                notes.push(format!(
                    "{} exited non-zero with no parsed diagnostics — stderr: {}",
                    c.label,
                    tail.join(" | ")
                ));
            }
            ran.push(c.label);
            diags.append(&mut found);
        }

        // Merge across checkers (clippy + check, build + vet) — drop exact dupes.
        let mut seen = std::collections::HashSet::new();
        diags.retain(|d| {
            let key = format!(
                "{}|{}|{}|{}",
                d["file"], d["line"], d["column"], d["message"]
            );
            seen.insert(key)
        });

        if ran.is_empty() {
            return Ok(json!({
                "supported": false,
                "language": lang.id(),
                "note": format!(
                    "detected {} but no checker could run. Skipped: {}",
                    lang.id(),
                    if skipped.is_empty() { "(none)".into() } else { skipped.join("; ") }
                ),
            }));
        }

        let errors = diags.iter().filter(|d| d["severity"] == "error").count();
        let warnings = diags.iter().filter(|d| d["severity"] == "warning").count();
        let mut result = json!({
            "supported": true,
            "language": lang.id(),
            "checkers_ran": ran,
            "errors": errors,
            "warnings": warnings,
            "diagnostics": diags,
        });
        if !skipped.is_empty() {
            result["checkers_skipped"] = json!(skipped);
        }
        if !notes.is_empty() {
            result["notes"] = json!(notes);
        }
        if net_denied {
            result[NET_DENIED] = Value::Bool(true);
        }
        Ok(result)
    }
}

struct UpdatePlan;

#[async_trait]
impl Tool for UpdatePlan {
    fn name(&self) -> &str {
        "update_plan"
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Plan
    }
    fn description(&self) -> &str {
        "Create and maintain your TODO list for the current task — this is your planning \
         tool and the user's live progress view. Call it PROACTIVELY: the moment a task \
         needs 3 or more steps, before doing anything else, call it with the full ordered \
         list of steps (first step `in_progress`, the rest `pending`). Then call it again \
         after each step to mark that step `completed` and set the next to `in_progress`. \
         ALWAYS pass the COMPLETE list every time (it replaces the previous one). At most \
         one step is `in_progress`; when the work is finished, every step is `completed` and \
         none is. A step that cannot be done is said so in `explanation`. Skipping this on a multi-step task is a mistake: the \
         user relies on it to see what you're doing. Optional `explanation`: a one-line \
         note about the update (shown above the list)."
    }
    fn blast_radius(&self) -> BlastRadius {
        BlastRadius::Read
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "explanation": { "type": "string", "description": "Optional one-line note about this plan update (what changed / why)." },
                "steps": {
                    "type": "array",
                    "description": "The full ordered list of steps.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "title": { "type": "string", "description": "Short imperative step description." },
                            "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] }
                        },
                        "required": ["title", "status"]
                    }
                }
            },
            "required": ["steps"]
        })
    }
    async fn execute(&self, args: &Value) -> Result<Value, ToolError> {
        let steps = args
            .get("steps")
            .and_then(Value::as_array)
            .ok_or_else(|| ToolError::Args(r#"expected array 'steps', not a JSON-encoded string. Example: {"steps":[{"title":"Inspect current files","status":"in_progress"}]}. No plan update applied"#.into()))?;
        let mut out = Vec::with_capacity(steps.len());
        // A state the plan cannot show is refused, never stored as another one.
        let mut active = 0;
        for s in steps {
            let title = s
                .get("title")
                .and_then(Value::as_str)
                .ok_or_else(|| ToolError::Args("each step needs a 'title'".into()))?;
            let status = match s.get("status").and_then(Value::as_str) {
                Some("pending") => "pending",
                Some("in_progress") => "in_progress",
                // `done` is an older name for the same state.
                Some("completed" | "done") => "completed",
                other => {
                    return Err(ToolError::Args(format!(
                        "step '{title}' has status {}; a step's status is pending, in_progress or completed. \
                         Mark a blocked or dropped step completed or pending and say why in `explanation`. \
                         No plan update applied",
                        other.map_or("missing".into(), |s| format!("'{s}'"))
                    )));
                }
            };
            active += usize::from(status == "in_progress");
            out.push(json!({ "title": title, "status": status }));
        }
        if active > 1 {
            return Err(ToolError::Args(
                "only one step can be in_progress at a time. No plan update applied".into(),
            ));
        }
        let done = out.iter().filter(|s| s["status"] == "completed").count();
        let mut result = json!({ "steps": out, "total": out.len(), "done": done });
        if let Some(exp) = args.get("explanation").and_then(Value::as_str)
            && !exp.trim().is_empty()
        {
            result["explanation"] = json!(exp.trim());
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_search_never_falls_back_to_the_daemon_environment() {
        let settings = SearchSettings {
            captured: true,
            ..Default::default()
        };
        // PATH always exists in normal execution; even a known non-empty
        // process value must not be used once the caller was captured.
        assert!(settings.secret(None, "PATH").is_none());
        assert!(settings.secret(Some(" "), "PATH").is_none());
        assert_eq!(
            settings.secret(Some(" caller-key "), "PATH").as_deref(),
            Some("caller-key")
        );
    }

    /// Scan source with the outline rules the same way the tool does.
    fn scan_outline(path: &str, src: &str) -> Vec<(String, String, usize)> {
        let rules = outline_rules(path);
        let mut out = Vec::new();
        for (i, line) in src.lines().enumerate() {
            for (kind, re) in &rules {
                if let Some(c) = re.captures(line)
                    && let Some(n) = c.name("name")
                {
                    out.push((kind.to_string(), n.as_str().to_string(), i + 1));
                    break;
                }
            }
        }
        out
    }

    #[test]
    fn code_outline_rust() {
        let src =
            "pub fn foo() {}\nstruct Bar;\n    async fn baz() {}\nimpl Bar {}\npub trait T {}\n";
        let s = scan_outline("x.rs", src);
        assert!(s.iter().any(|(k, n, _)| k == "fn" && n == "foo"));
        assert!(s.iter().any(|(k, n, _)| k == "struct" && n == "Bar"));
        assert!(s.iter().any(|(k, n, _)| k == "fn" && n == "baz"));
        assert!(s.iter().any(|(k, n, _)| k == "impl" && n == "Bar"));
        assert!(s.iter().any(|(k, n, _)| k == "trait" && n == "T"));
    }

    #[test]
    fn code_outline_python() {
        let src = "class A:\n    def m(self):\n        pass\nasync def h():\n    pass\n";
        let s = scan_outline("x.py", src);
        assert!(
            s.iter()
                .any(|(k, n, l)| k == "class" && n == "A" && *l == 1)
        );
        assert!(s.iter().any(|(k, n, _)| k == "def" && n == "m"));
        assert!(s.iter().any(|(k, n, _)| k == "def" && n == "h"));
    }

    #[test]
    fn code_outline_unknown_ext_is_empty() {
        assert!(outline_rules("notes.txt").is_empty());
    }

    #[test]
    fn ssrf_guard_blocks_internal_and_bad_schemes() {
        // IP literals and a non-http scheme need no DNS, so this is hermetic.
        for bad in [
            "http://127.0.0.1/x",
            "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
            "http://10.0.0.5/",
            "http://192.168.1.1/",
            "http://172.16.0.1/",
            "http://[::1]/",
            "http://0.0.0.0/",
            "http://100.64.0.1/",       // CGNAT
            "ftp://example.com/passwd", // disallowed scheme
            "file:///etc/passwd",       // disallowed scheme
        ] {
            let u = reqwest::Url::parse(bad).unwrap();
            assert!(
                resolve_public_url_with(&u, |_, _| panic!("IP literals must not resolve")).is_err(),
                "should block {bad}"
            );
        }
        // A public IP literal passes the guard.
        let ok = reqwest::Url::parse("http://1.1.1.1/").unwrap();
        assert!(
            resolve_public_url_with(&ok, |_, _| panic!("IP literals must not resolve")).is_ok(),
            "public address should pass"
        );
    }

    #[test]
    fn ssrf_resolution_rejects_rebinding_mixed_answers_and_metadata() {
        let url = reqwest::Url::parse("https://attacker.example/path").unwrap();
        let public: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let private: SocketAddr = "10.0.0.7:443".parse().unwrap();
        let loopback_v6: SocketAddr = "[::1]:443".parse().unwrap();
        let nat64_metadata: SocketAddr = "[64:ff9b::a9fe:a9fe]:443".parse().unwrap();
        let six_to_four_loopback: SocketAddr = "[2002:7f00:1::]:443".parse().unwrap();
        let metadata: SocketAddr = "169.254.169.254:443".parse().unwrap();

        for answers in [
            vec![public, private],
            vec![public, loopback_v6],
            vec![public, nat64_metadata],
            vec![six_to_four_loopback],
            vec![metadata],
        ] {
            assert!(
                resolve_public_url_with(&url, |_, _| Ok(answers.clone())).is_err(),
                "every answer set containing a non-public address must fail"
            );
        }

        // A rebinding resolver would return public during validation and private
        // during reqwest's lookup. Resolution now happens exactly once and that
        // result is retained for ClientBuilder::resolve_to_addrs.
        let calls = std::cell::Cell::new(0usize);
        let target = resolve_public_url_with(&url, |_, _| {
            let call = calls.get();
            calls.set(call + 1);
            Ok(if call == 0 {
                vec![public]
            } else {
                vec![private]
            })
        })
        .unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(target.addrs, vec![public]);
        fetch_client(&target).expect("a pinned client can be constructed");
        assert_eq!(
            calls.get(),
            1,
            "building the client must not invoke the validating resolver again"
        );

        let public_v6: SocketAddr = "[2606:4700:4700::1111]:443".parse().unwrap();
        let v6_target =
            resolve_public_url_with(&url, |_, _| Ok(vec![public_v6])).expect("public IPv6");
        assert_eq!(v6_target.addrs, vec![public_v6]);
    }

    #[test]
    fn ssrf_redirect_hops_are_independently_resolved_and_pinned() {
        let first = reqwest::Url::parse("https://public.example/start").unwrap();
        let next = first.join("https://redirect.example/final").unwrap();
        let public: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let rebound: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let calls = std::cell::RefCell::new(Vec::new());

        let mut resolver = |host: &str, _port: u16| {
            calls.borrow_mut().push(host.to_string());
            if host == "public.example" {
                Ok(vec![public])
            } else {
                Ok(vec![rebound])
            }
        };
        let first_target = resolve_public_url_with(&first, &mut resolver).unwrap();
        assert_eq!(first_target.addrs, vec![public]);
        assert!(
            resolve_public_url_with(&next, &mut resolver).is_err(),
            "redirect target resolving to loopback must be blocked"
        );
        assert_eq!(
            calls.into_inner(),
            vec!["public.example", "redirect.example"]
        );
    }

    #[test]
    fn ssrf_connected_peer_must_match_the_pinned_public_socket() {
        let target = PublicTarget {
            host: "public.example".into(),
            addrs: vec!["93.184.216.34:443".parse().unwrap()],
        };
        assert!(validate_connected_peer(Some(target.addrs[0]), &target).is_ok());
        assert!(validate_connected_peer(Some("127.0.0.1:443".parse().unwrap()), &target).is_err());
        assert!(validate_connected_peer(Some("1.1.1.1:443".parse().unwrap()), &target).is_err());
        assert!(validate_connected_peer(None, &target).is_err());
    }

    #[tokio::test]
    async fn references_whole_word_and_definition_flag() {
        let dir = test_support::scratch("medha-refs");
        // `helper` is defined once and called once; `helperx` must NOT match.
        std::fs::write(
            dir.join("a.rs"),
            "fn helper() {}\nfn main() {\n    helper();\n    let helperx = 1;\n}\n",
        )
        .unwrap();
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let tool = References {
            sbx,
            lsp: Arc::new(Mutex::new(None)),
        };
        let out = tool.execute(&json!({ "symbol": "helper" })).await.unwrap();
        // Whole-word: matches the def line and the call, but NOT `helperx`.
        assert_eq!(
            out["count"].as_u64().unwrap(),
            2,
            "should match the def line and the call, not helperx"
        );
        // No language server wired here, so the text scan is the answer and says so.
        assert_eq!(out["backend"], "text");
        // The recorded column is what a language server would be handed to
        // resolve the symbol. It must index the RAW line — the call site is
        // indented four spaces, so a column derived from the trimmed display
        // text would land before the identifier and resolve nothing.
        let call = out["references"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["line"] == 3)
            .expect("the indented call site");
        assert_eq!(call["col"], 4, "column must index the untrimmed line");
        let refs = out["references"].as_array().unwrap();
        assert!(
            refs.iter()
                .all(|r| r["text"].as_str().unwrap().contains("helper"))
        );
    }

    #[tokio::test]
    async fn tree_lists_nested_structure() {
        let dir = test_support::scratch("medha-tree");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src").join("main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.join("README.md"), "# hi").unwrap();
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let tool = Tree { sbx };
        let out = tool.execute(&json!({ "depth": 2 })).await.unwrap();
        let tree = out["tree"].as_str().unwrap();
        assert!(tree.contains("src/"), "tree: {tree}");
        assert!(tree.contains("main.rs"));
        assert!(tree.contains("README.md"));
    }

    #[tokio::test]
    async fn write_owns_whole_files_and_edit_only_changes_part() {
        let dir = test_support::scratch("medha-tools");
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let reg = ToolRegistry::with_workspace(sbx, mem_artifacts());
        let call = |tool: &str, args: Value| ToolIntent {
            id: tool.into(),
            tool: tool.into(),
            args,
        };

        for content in ["first\n", "second\n"] {
            let obs = reg
                .execute(&call(
                    "write",
                    json!({ "path": "a.txt", "content": content }),
                ))
                .await;
            assert_eq!(
                obs.status,
                kernel::ObsStatus::Ok,
                "write creates, then replaces"
            );
        }
        let refused = reg
            .execute(&call("edit", json!({ "path": "a.txt", "content": "x" })))
            .await;
        assert_eq!(refused.status, kernel::ObsStatus::Error);
        assert!(
            refused.payload.to_string().contains("use `write`"),
            "{}",
            refused.payload
        );
        let changed = reg
            .execute(&call(
                "edit",
                json!({ "path": "a.txt", "old_string": "second", "new_string": "third" }),
            ))
            .await;
        assert_eq!(changed.status, kernel::ObsStatus::Ok);
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "third\n"
        );
        let schema = reg
            .specs()
            .into_iter()
            .find(|spec| spec.name == "edit")
            .unwrap()
            .schema;
        assert!(
            schema["properties"].get("content").is_none(),
            "edit no longer offers whole-file content"
        );
    }

    #[tokio::test]
    async fn registry_executes_fs_write_then_read() {
        let dir = test_support::scratch("medha-tools");
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let reg = ToolRegistry::with_workspace(sbx, mem_artifacts());

        // specs are exposed and sorted
        let names: Vec<String> = reg.specs().into_iter().map(|s| s.name).collect();
        assert!(names.contains(&"edit".to_string()));

        let write = ToolIntent {
            id: "1".into(),
            tool: "write".into(),
            args: json!({ "path": "x.txt", "content": "hi" }),
        };
        let obs = reg.execute(&write).await;
        assert_eq!(obs.status, kernel::ObsStatus::Ok);

        let read = ToolIntent {
            id: "2".into(),
            tool: "read".into(),
            args: json!({ "path": "x.txt" }),
        };
        let obs = reg.execute(&read).await;
        assert_eq!(obs.payload["content"], "hi");
    }

    #[tokio::test]
    async fn lsp_registration_exposes_tools_and_annotates_rust_writes() {
        let dir = test_support::scratch("medha-lsp-tools");
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let mut reg = ToolRegistry::with_workspace(sbx, mem_artifacts());
        reg.register_lsp(Arc::new(lsp::LspManager::new(
            dir.to_path_buf(),
            lsp::Config {
                enabled: false,
                ..lsp::Config::default()
            },
        )));

        // Two tools, not nine: every read-only query shares `lsp`, and only
        // starting a server — which spawns a process — is addressed separately.
        let names: Vec<String> = reg.specs().into_iter().map(|spec| spec.name).collect();
        assert!(names.contains(&"lsp".to_string()));
        assert!(names.contains(&"lsp.start".to_string()));
        assert!(
            !names
                .iter()
                .any(|name| name.starts_with("lsp.") && name != "lsp.start"),
            "{names:?}"
        );
        let ops = reg
            .specs()
            .into_iter()
            .find(|spec| spec.name == "lsp")
            .map(|spec| spec.schema["properties"]["op"]["enum"].clone())
            .unwrap();
        for op in [
            "definition",
            "references",
            "implementation",
            "hover",
            "document_symbols",
            "symbols",
            "call_hierarchy",
            "diagnostics",
            "status",
        ] {
            assert!(
                ops.as_array().unwrap().iter().any(|value| value == op),
                "op {op} must remain reachable: {ops}"
            );
        }

        let observation = reg
            .execute(&ToolIntent {
                id: "lsp-write".into(),
                tool: "write".into(),
                args: json!({ "path": "main.rs", "content": "fn main() {}" }),
            })
            .await;
        assert_eq!(observation.status, kernel::ObsStatus::Ok);
        assert_eq!(observation.payload["lsp"]["status"], "unavailable");
    }

    /// End-to-end proof that `shell.exec`, routed through a native-backed
    /// workspace, is actually confined: an in-workspace write succeeds, HOME is
    /// remapped, and an absolute write to the host HOME is blocked.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn shell_exec_is_jailed_under_native_backend() {
        if !sandbox::native_sandbox_supported() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("medha-shelljail-{}", ulid_like()));
        std::fs::create_dir_all(&dir).unwrap();
        let backend = sandbox::select_backend(
            &sandbox::SandboxConfig {
                backend: sandbox::BackendKind::Native,
                net: sandbox::NetPolicy::Allow,
                ..Default::default()
            },
            vec![],
            sandbox::ApprovedRoots::default(),
            sandbox::NetworkGrant::default(),
        );
        let sbx = Arc::new(
            WorkspaceSandbox::new_jailed(&dir)
                .unwrap()
                .with_exec_backend(backend),
        );
        let reg = ToolRegistry::with_workspace(sbx, mem_artifacts());

        let inside = reg
            .execute(&ToolIntent {
                id: "1".into(),
                tool: "shell.exec".into(),
                args: json!({ "command": "touch inside.txt" }),
            })
            .await;
        assert_eq!(
            inside.payload["exit_code"].as_i64(),
            Some(0),
            "in-workspace write should succeed"
        );
        assert!(dir.join("inside.txt").exists());

        let marker = format!(".medha-shelljail-escape-{}", ulid_like());
        let home = std::env::var("HOME").unwrap();
        let host_marker = std::path::Path::new(&home).join(&marker);
        let escaped_path = host_marker.to_string_lossy().replace('"', "\\\"");
        let outside = reg
            .execute(&ToolIntent {
                id: "2".into(),
                tool: "shell.exec".into(),
                args: json!({ "command": format!("touch \"{escaped_path}\"") }),
            })
            .await;
        assert_ne!(
            outside.payload["exit_code"].as_i64(),
            Some(0),
            "shell write to the host HOME must be blocked"
        );
        assert!(!host_marker.exists(), "escape file must not exist");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn update_plan_echoes_steps_and_counts_done() {
        let dir = test_support::scratch("medha-tools");
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let reg = ToolRegistry::with_workspace(sbx, mem_artifacts());
        let obs = reg
            .execute(&ToolIntent {
                id: "p".into(),
                tool: "update_plan".into(),
                args: json!({ "steps": [
                    { "title": "read files", "status": "done" },
                    { "title": "write page", "status": "in_progress" },
                    { "title": "verify", "status": "pending" }
                ] }),
            })
            .await;
        assert_eq!(obs.status, kernel::ObsStatus::Ok);
        assert_eq!(obs.payload["total"], 3);
        assert_eq!(obs.payload["done"], 1);
        assert_eq!(obs.payload["steps"][1]["status"], "in_progress");
    }

    #[tokio::test]
    async fn update_plan_enforces_single_active_and_keeps_explanation() {
        let dir = test_support::scratch("medha-plan");
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let reg = ToolRegistry::with_workspace(sbx, mem_artifacts());
        let plan = |second: &str| ToolIntent {
            id: "p".into(),
            tool: "update_plan".into(),
            args: json!({ "explanation": "starting the write", "steps": [
                { "title": "a", "status": "in_progress" },
                { "title": "b", "status": second },
                { "title": "c", "status": "pending" }
            ] }),
        };
        let refused = reg.execute(&plan("in_progress")).await;
        assert_ne!(
            refused.status,
            kernel::ObsStatus::Ok,
            "a second active step is refused, not demoted"
        );
        let kept = reg.execute(&plan("pending")).await;
        assert_eq!(kept.payload["steps"][1]["status"], "pending");
        assert_eq!(kept.payload["explanation"], "starting the write");
    }

    #[test]
    fn extract_pdf_text_smoke() {
        // Set MEDHA_TEST_PDF=/path/to.pdf to exercise against a real file.
        let Ok(path) = std::env::var("MEDHA_TEST_PDF") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let out = extract_pdf_text(&bytes);
        assert!(!out.is_empty());
        assert!(
            !out.starts_with("[web fetch: could not"),
            "extraction errored: {out}"
        );
        eprintln!(
            "extracted {} chars; head: {:?}",
            out.len(),
            &out[..out.len().min(120)]
        );
    }

    #[test]
    fn html_to_markdown_converts_and_caps_large_input() {
        let md = html_to_markdown("<h1>Title</h1><p>Hello <b>world</b></p>");
        assert!(md.contains("Title"), "converts basic HTML");
        // Oversized input is truncated before the recursive parser sees it.
        let big = format!("<p>{}</p>", "x".repeat(6 * 1024 * 1024));
        let out = html_to_markdown(&big);
        assert!(out.len() <= 5 * 1024 * 1024, "large input is capped");
    }

    #[tokio::test]
    async fn unknown_tool_is_denied() {
        let dir = test_support::scratch("medha-tools");
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let reg = ToolRegistry::with_workspace(sbx, mem_artifacts());
        let obs = reg
            .execute(&ToolIntent {
                id: "9".into(),
                tool: "nope".into(),
                args: json!({}),
            })
            .await;
        assert_eq!(obs.status, kernel::ObsStatus::Denied);
    }

    #[test]
    fn ddg_lite_snippets_pair_structurally_not_by_index() {
        let html = r#"<table>
            <tr><td><a class="result-link" href="https://one.example/">One</a></td></tr>
            <tr><td><a class="result-link" href="https://two.example/">Two</a></td></tr>
            <tr><td class="result-snippet">snippet for two</td></tr>
        </table>"#;
        let out = parse_ddg_lite(html, 10);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["title"], "One");
        assert_eq!(out[0]["snippet"], "", "missing snippet must stay missing");
        assert_eq!(out[1]["title"], "Two");
        assert_eq!(
            out[1]["snippet"], "snippet for two",
            "snippet stays with ITS result"
        );
    }

    #[tokio::test]
    async fn read_artifact_pages_snap_to_char_boundaries() {
        let dir = test_support::scratch("medha-tools");
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let store = mem_artifacts();
        let reg = ToolRegistry::with_workspace(sbx, store.clone());
        // "héllo wörld" repeated — page length 5 cuts mid-'é' (2 bytes).
        let text = "héllo wörld ".repeat(10);
        let hash = store.put(text.as_bytes()).unwrap();

        let page1 = reg
            .execute(&ToolIntent {
                id: "1".into(),
                tool: "read".into(),
                args: json!({ "hash": hash, "offset": 0, "length": 2 }),
            })
            .await;
        let c1 = page1.payload["content"].as_str().unwrap();
        assert!(
            !c1.contains('\u{FFFD}'),
            "no replacement char at a cut page edge: {c1:?}"
        );
        assert_eq!(c1, "h", "the split 'é' is dropped, not mangled");
        // Continue from next_offset: the dropped bytes re-appear.
        let next = page1.payload["next_offset"].as_u64().unwrap();
        assert_eq!(next, 1, "resume where the complete chars ended");
        let page2 = reg
            .execute(&ToolIntent {
                id: "2".into(),
                tool: "read".into(),
                args: json!({ "hash": hash, "offset": next, "length": 4 }),
            })
            .await;
        let c2 = page2.payload["content"].as_str().unwrap();
        assert!(
            !c2.contains('\u{FFFD}'),
            "leading continuation bytes snapped: {c2:?}"
        );
        assert_eq!(c2, "éll");
    }

    #[tokio::test]
    async fn read_artifact_caps_omitted_and_oversized_page_lengths() {
        let store = mem_artifacts();
        let bytes = vec![b'x'; page_limit() + 17];
        let hash = store.put(&bytes).unwrap();
        let tool = ReadArtifact {
            store: store.clone(),
        };

        for args in [
            json!({ "hash": hash }),
            json!({ "hash": hash, "length": u64::MAX }),
        ] {
            let page = tool.execute(&args).await.unwrap();
            let length = page["length"].as_u64().unwrap() as usize;
            assert!(
                length <= page_limit(),
                "every tool page must stay within the hard allocation ceiling"
            );
            assert_eq!(page["content"].as_str().unwrap().len(), length);
            assert_eq!(
                page["next_offset"], length,
                "the caller can continue without losing bytes"
            );
        }
    }

    /// The paging tool must never hand back a result that the kernel then
    /// spills: that replaces the page with a 2k head plus a *new* hash, so the
    /// model pages its own output and converges only at the head size. This is
    /// the invariant that keeps a large artifact a few calls instead of dozens.
    #[tokio::test]
    async fn a_read_artifact_page_never_itself_spills() {
        let store = mem_artifacts();
        // Content that escapes badly: every quote and newline doubles in JSON,
        // so a page sized on raw bytes alone would encode past the threshold.
        let text = "\"quoted\"\n\ttabbed\\\n".repeat(4_000);
        let hash = store.put(text.as_bytes()).unwrap();
        let tool = ReadArtifact {
            store: store.clone(),
        };

        let mut offset = 0u64;
        let mut pages = 0;
        let mut seen = String::new();
        loop {
            let page = tool
                .execute(&json!({ "hash": hash, "offset": offset }))
                .await
                .unwrap();
            let encoded = serde_json::to_string(&page).unwrap().len();
            assert!(
                encoded <= kernel::result_limit(),
                "page at offset {offset} encodes to {encoded} bytes, over the \
                 {} result limit — it would be re-spilled",
                kernel::result_limit()
            );
            seen.push_str(page["content"].as_str().unwrap());
            pages += 1;
            assert!(pages < 100, "paging must make progress, not stall");
            match page["next_offset"].as_u64() {
                Some(next) => {
                    assert!(next > offset, "next_offset must advance");
                    offset = next;
                }
                None => break,
            }
        }
        assert_eq!(seen, text, "paging reassembles the artifact byte for byte");
    }

    #[tokio::test]
    async fn fs_read_streams_a_tiny_range_from_a_sparse_multigigabyte_file() {
        let dir = test_support::scratch("medha-tools");
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let reg = ToolRegistry::with_workspace(sbx, mem_artifacts());
        let path = dir.join("big.txt");
        std::fs::write(&path, "line\n".repeat(20)).unwrap();
        // A sparse 5 GiB tail makes this an actual multi-gigabyte input without
        // consuming disk space. The range reader must stop after three lines;
        // loading the file first would attempt a multi-gigabyte allocation.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(5 * 1024 * 1024 * 1024)
            .unwrap();

        let whole = reg
            .execute(&ToolIntent {
                id: "1".into(),
                tool: "read".into(),
                args: json!({ "path": "big.txt" }),
            })
            .await;
        assert_eq!(
            whole.status,
            kernel::ObsStatus::Error,
            "whole read must refuse"
        );
        assert!(
            whole.payload.to_string().contains("offset"),
            "error points at ranged reads"
        );

        let ranged = reg
            .execute(&ToolIntent {
                id: "2".into(),
                tool: "read".into(),
                args: json!({ "path": "big.txt", "offset": 1, "limit": 3 }),
            })
            .await;
        assert_eq!(
            ranged.status,
            kernel::ObsStatus::Ok,
            "ranged read still works"
        );
        assert_eq!(ranged.payload["content"], "line\n".repeat(3));
        assert_eq!(ranged.payload["bytes_scanned"], 15);
        assert_eq!(ranged.payload["has_more"], true);
        assert_eq!(ranged.payload["total_lines"], Value::Null);
    }

    #[tokio::test]
    async fn edit_refuses_when_file_changed_after_preview() {
        let dir = test_support::scratch("medha-tools");
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let reg = ToolRegistry::with_workspace(sbx.clone(), mem_artifacts());

        sbx.write("p.txt", "alpha\nbeta\n").await.unwrap();
        let intent = ToolIntent {
            id: "1".into(),
            tool: "edit".into(),
            args: json!({ "path": "p.txt", "old_string": "beta", "new_string": "BETA" }),
        };
        // Gate flow: preview pins the content, then the file changes underneath.
        assert!(reg.preview(&intent).await.is_some());
        sbx.write("p.txt", "alpha\nbeta\nnew line sneaked in\n")
            .await
            .unwrap();
        let obs = reg.execute(&intent).await;
        assert_eq!(
            obs.status,
            kernel::ObsStatus::Error,
            "stale preview must refuse"
        );
        assert!(
            obs.payload
                .to_string()
                .contains("changed after the approved preview")
        );

        // Re-running (fresh preview against current content) succeeds.
        let intent2 = ToolIntent {
            id: "2".into(),
            ..intent.clone()
        };
        assert!(reg.preview(&intent2).await.is_some());
        let obs2 = reg.execute(&intent2).await;
        assert_eq!(obs2.status, kernel::ObsStatus::Ok);

        // multi_edit gets the same guard.
        let mintent = ToolIntent {
            id: "3".into(),
            tool: "edit".into(),
            args: json!({ "path": "p.txt", "edits": [{ "old_string": "alpha", "new_string": "ALPHA" }] }),
        };
        assert!(reg.preview(&mintent).await.is_some());
        sbx.write("p.txt", "changed\nalpha\n").await.unwrap();
        let mobs = reg.execute(&mintent).await;
        assert_eq!(
            mobs.status,
            kernel::ObsStatus::Error,
            "stale multi_edit preview must refuse"
        );
    }

    #[tokio::test]
    async fn grep_reports_a_missing_search_path() {
        let dir = std::env::temp_dir().join(format!("medha-grep-missing-{}", ulid_like()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = Grep {
            sbx: Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap()),
            store: mem_artifacts(),
        };
        let result = tool
            .execute(&json!({"pattern": "needle", "path": "missing"}))
            .await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(
            result.is_err(),
            "a missing search root must not look like zero matches: {result:?}"
        );
    }

    #[tokio::test]
    async fn grep_handles_large_context_without_overflow() {
        let dir = std::env::temp_dir().join(format!("medha-grep-context-{}", ulid_like()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("sample.txt"), "before\nneedle\nafter\n").unwrap();
        let tool = Grep {
            sbx: Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap()),
            store: mem_artifacts(),
        };
        let out = tool
            .execute(&json!({"pattern": "needle", "context": u64::MAX}))
            .await
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(out["count"], 1);
        assert_eq!(out["matches"][0]["context"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn fs_edit_diffs_and_grep_finds() {
        let dir = test_support::scratch("medha-tools");
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let reg = ToolRegistry::with_workspace(sbx, mem_artifacts());

        reg.execute(&ToolIntent {
            id: "1".into(),
            tool: "write".into(),
            args: json!({ "path": "f.txt", "content": "alpha\nbeta\ngamma\n" }),
        })
        .await;

        // edit: replace a unique line, expect a diff with -/+ lines
        let edit = reg
            .execute(&ToolIntent {
                id: "2".into(),
                tool: "edit".into(),
                args: json!({ "path": "f.txt", "old_string": "beta", "new_string": "BETA" }),
            })
            .await;
        assert_eq!(edit.status, kernel::ObsStatus::Ok);
        let diff = edit.payload["diff"].as_str().unwrap();
        assert!(diff.contains("-beta"), "diff shows removal");
        assert!(diff.contains("+BETA"), "diff shows insertion");

        // grep finds the edited content
        let g = reg
            .execute(&ToolIntent {
                id: "3".into(),
                tool: "grep".into(),
                args: json!({ "pattern": "BETA", "path": "." }),
            })
            .await;
        assert_eq!(g.status, kernel::ObsStatus::Ok);
        assert!(g.payload["count"].as_u64().unwrap() >= 1);

        // edit with a non-unique match is rejected (no replace_all)
        let bad = reg
            .execute(&ToolIntent {
                id: "4".into(),
                tool: "edit".into(),
                args: json!({ "path": "f.txt", "old_string": "a", "new_string": "x" }),
            })
            .await;
        assert_eq!(bad.status, kernel::ObsStatus::Error);
    }

    #[test]
    fn multi_edit_applies_in_order_and_is_atomic() {
        let src = "one two three\n";
        // Sequential edits, each seeing the previous result.
        let ok = apply_edits(
            src,
            &[
                json!({ "old_string": "one", "new_string": "1" }),
                json!({ "old_string": "1 two", "new_string": "1-2" }),
            ],
        )
        .unwrap();
        assert_eq!(ok, ("1-2 three\n".to_string(), false, Vec::new()));
        // A missing old_string aborts the WHOLE batch (nothing applied).
        let err = apply_edits(
            src,
            &[
                json!({ "old_string": "one", "new_string": "1" }),
                json!({ "old_string": "nope", "new_string": "x" }),
            ],
        );
        assert!(
            err.is_err(),
            "batch must fail atomically on a missing match"
        );
        // Ambiguous match without replace_all is rejected.
        assert!(apply_edits("a a a", &[json!({ "old_string": "a", "new_string": "b" })]).is_err());
        assert_eq!(
            apply_edits(
                "a a a",
                &[json!({ "old_string": "a", "new_string": "b", "replace_all": true })]
            )
            .unwrap(),
            ("b b b".to_string(), false, Vec::new())
        );
    }

    #[test]
    fn safe_git_arg_rejects_flag_like_values() {
        assert!(safe_git_arg("HEAD~3").is_ok());
        assert!(safe_git_arg("src/main.rs").is_ok());
        assert!(safe_git_arg("--upload-pack=evil").is_err());
        assert!(safe_git_arg("-x").is_err());
    }

    #[test]
    fn cargo_diagnostics_parses_compiler_messages() {
        // One compiler-message line + one unrelated line (build-script/artifact).
        let stdout = concat!(
            r#"{"reason":"compiler-artifact","target":{"name":"x"}}"#,
            "\n",
            r#"{"reason":"compiler-message","message":{"level":"error","message":"mismatched types","code":{"code":"E0308"},"spans":[{"is_primary":true,"file_name":"src/lib.rs","line_start":42,"column_start":9}]}}"#,
            "\n",
            r#"{"reason":"compiler-message","message":{"level":"note","message":"just a note","spans":[]}}"#,
        );
        let diags = cargo_diagnostics(stdout, "");
        assert_eq!(
            diags.len(),
            1,
            "keeps errors/warnings, drops notes and artifacts"
        );
        assert_eq!(diags[0]["severity"], "error");
        assert_eq!(diags[0]["file"], "src/lib.rs");
        assert_eq!(diags[0]["line"], 42);
        assert_eq!(diags[0]["code"], "E0308");
    }

    #[test]
    fn tsc_and_ruff_parsers_extract_structured_diagnostics() {
        // tsc --pretty false
        let tsc = "src/app.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.\nnot a diagnostic line";
        let d = tsc_diagnostics(tsc, "");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0]["file"], "src/app.ts");
        assert_eq!(d[0]["line"], 12);
        assert_eq!(d[0]["column"], 5);
        assert_eq!(d[0]["code"], "TS2322");
        assert_eq!(d[0]["severity"], "error");

        // ruff --output-format=json
        let ruff = r#"[{"filename":"m.py","location":{"row":3,"column":1},"code":"F401","message":"unused import"}]"#;
        let r = ruff_diagnostics(ruff, "");
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["file"], "m.py");
        assert_eq!(r[0]["line"], 3);
        assert_eq!(r[0]["code"], "F401");
        assert_eq!(r[0]["severity"], "warning");
        // Non-JSON (e.g. ruff not installed / crashed) → no diagnostics, no panic.
        assert!(ruff_diagnostics("error: ruff not found", "").is_empty());
    }

    #[test]
    fn go_parsers_split_build_errors_from_vet_warnings() {
        // go build → stderr, severity error; skips `# package` header lines.
        let build = "# example.com/m\n./main.go:10:6: undefined: Foo\n";
        let b = gobuild_diagnostics("", build);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0]["severity"], "error");
        assert_eq!(b[0]["file"], "./main.go");
        assert_eq!(b[0]["line"], 10);
        assert_eq!(b[0]["column"], 6);

        // go vet → stderr, severity warning; column optional.
        let vet = "./main.go:7: Printf format %d has arg s of wrong type string\n";
        let v = govet_diagnostics("", vet);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0]["severity"], "warning");
        assert_eq!(v[0]["line"], 7);
    }

    #[test]
    fn eslint_and_cppcheck_and_java_parsers() {
        // eslint --format json: severity 2=error, 1=warning.
        let eslint = r#"[{"filePath":"/a/app.js","messages":[{"line":3,"column":5,"severity":2,"ruleId":"no-undef","message":"'x' is not defined"},{"line":9,"column":1,"severity":1,"ruleId":"semi","message":"Missing semicolon"}]}]"#;
        let e = eslint_diagnostics(eslint, "");
        assert_eq!(e.len(), 2);
        assert_eq!(e[0]["severity"], "error");
        assert_eq!(e[0]["file"], "/a/app.js");
        assert_eq!(e[0]["code"], "no-undef");
        assert_eq!(e[1]["severity"], "warning");

        // cppcheck template on stderr: file:line:col:severity:id:message
        let cpp = "src/x.cpp:12:3:error:nullPointer:Null pointer dereference\nsrc/x.cpp:20:1:style:unusedVariable:Unused variable 'k'\n";
        let c = cppcheck_diagnostics("", cpp);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0]["severity"], "error");
        assert_eq!(c[0]["line"], 12);
        assert_eq!(c[0]["code"], "nullPointer");
        assert_eq!(c[1]["severity"], "warning"); // style → warning

        // java: Maven [ERROR] path:[l,c] and javac path:l: error:
        let mvn = "[ERROR] /s/App.java:[8,17] cannot find symbol";
        let javac = "/s/App.java:15: error: ';' expected";
        let j = java_diagnostics(&format!("{mvn}\n{javac}"), "");
        assert_eq!(j.len(), 2);
        assert_eq!(j[0]["file"], "/s/App.java");
        assert_eq!(j[0]["line"], 8);
        assert_eq!(j[0]["column"], 17);
        assert_eq!(j[1]["line"], 15);
        assert_eq!(j[1]["severity"], "error");
    }

    #[tokio::test]
    async fn multi_edit_writes_once_or_not_at_all() {
        let dir = test_support::scratch("medha-tools");
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let reg = ToolRegistry::with_workspace(sbx, mem_artifacts());
        reg.execute(&ToolIntent {
            id: "1".into(),
            tool: "write".into(),
            args: json!({ "path": "f.txt", "content": "alpha\nbeta\n" }),
        })
        .await;
        // Ambiguous merged-tool arguments must not silently become a whole-file write.
        for args in [
            json!({"path":"f.txt", "content":"overwrite", "new_string":"replacement"}),
            json!({"path":"f.txt", "content":"overwrite", "replace_all":true}),
        ] {
            let result = reg
                .execute(&ToolIntent {
                    id: "mixed".into(),
                    tool: "edit".into(),
                    args,
                })
                .await;
            assert_eq!(result.status, kernel::ObsStatus::Error);
        }
        // A batch where the second edit can't match must leave the file untouched.
        let bad = reg
            .execute(&ToolIntent {
                id: "2".into(),
                tool: "edit".into(),
                args: json!({ "path": "f.txt", "edits": [
                    { "old_string": "alpha", "new_string": "ALPHA" },
                    { "old_string": "nonexistent", "new_string": "x" }
                ] }),
            })
            .await;
        assert_eq!(bad.status, kernel::ObsStatus::Error);
        let after = reg
            .execute(&ToolIntent {
                id: "3".into(),
                tool: "read".into(),
                args: json!({ "path": "f.txt" }),
            })
            .await;
        assert!(
            after.payload["content"].as_str().unwrap().contains("alpha"),
            "must not be partially edited"
        );
    }

    #[tokio::test]
    async fn preview_renders_a_real_diff_without_writing() {
        let dir = test_support::scratch("medha-tools");
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let reg = ToolRegistry::with_workspace(sbx, mem_artifacts());

        reg.execute(&ToolIntent {
            id: "1".into(),
            tool: "write".into(),
            args: json!({ "path": "f.txt", "content": "alpha\nbeta\ngamma\n" }),
        })
        .await;

        // fs.edit preview shows the change and does NOT modify the file.
        let prev = reg
            .preview(&ToolIntent {
                id: "2".into(),
                tool: "edit".into(),
                args: json!({ "path": "f.txt", "old_string": "beta", "new_string": "BETA" }),
            })
            .await
            .expect("edit preview should render a diff");
        assert!(
            prev.contains("-beta") && prev.contains("+BETA"),
            "preview is a real diff: {prev}"
        );
        // The file is untouched (preview is side-effect-free).
        let after = reg
            .execute(&ToolIntent {
                id: "3".into(),
                tool: "read".into(),
                args: json!({ "path": "f.txt" }),
            })
            .await;
        assert!(after.payload["content"].as_str().unwrap().contains("beta"));

        // A brand-new file previews as all-additions.
        let np = reg
            .preview(&ToolIntent {
                id: "4".into(),
                tool: "write".into(),
                args: json!({ "path": "new.txt", "content": "hello\n" }),
            })
            .await
            .expect("write preview should render additions");
        assert!(
            np.contains("+hello"),
            "new-file preview shows additions: {np}"
        );

        // An edit whose old_string is absent previews the failure, not a diff.
        let miss = reg
            .preview(&ToolIntent {
                id: "5".into(),
                tool: "edit".into(),
                args: json!({ "path": "f.txt", "old_string": "nope", "new_string": "x" }),
            })
            .await
            .expect("should explain the miss");
        assert!(miss.contains("not found"), "preview flags the miss: {miss}");
    }

    #[tokio::test]
    async fn fs_write_rejects_every_intervening_preview_state_change() {
        let dir = std::env::temp_dir().join(format!("medha-write-pin-{}", ulid_like()));
        std::fs::create_dir_all(&dir).unwrap();
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let reg = ToolRegistry::with_workspace(sbx, mem_artifacts());

        let attempt = |id: &str, path: &str, content: &str| ToolIntent {
            id: id.into(),
            tool: "write".into(),
            args: json!({ "path": path, "content": content }),
        };

        // Content edit.
        std::fs::write(dir.join("content.txt"), "previewed").unwrap();
        let intent = attempt("content", "content.txt", "approved");
        reg.preview(&intent).await.expect("write preview");
        std::fs::write(dir.join("content.txt"), "changed").unwrap();
        assert_eq!(reg.execute(&intent).await.status, kernel::ObsStatus::Error);
        assert_eq!(
            std::fs::read_to_string(dir.join("content.txt")).unwrap(),
            "changed"
        );

        // Deletion.
        std::fs::write(dir.join("deleted.txt"), "previewed").unwrap();
        let intent = attempt("delete", "deleted.txt", "approved");
        reg.preview(&intent).await.expect("write preview");
        std::fs::remove_file(dir.join("deleted.txt")).unwrap();
        assert_eq!(reg.execute(&intent).await.status, kernel::ObsStatus::Error);
        assert!(!dir.join("deleted.txt").exists());

        // Same-content replacement: the digest is unchanged, so file identity
        // must be part of the pin.
        std::fs::write(dir.join("replaced.txt"), "same bytes").unwrap();
        let intent = attempt("replace", "replaced.txt", "approved");
        reg.preview(&intent).await.expect("write preview");
        std::fs::write(dir.join("replacement.tmp"), "same bytes").unwrap();
        std::fs::rename(dir.join("replacement.tmp"), dir.join("replaced.txt")).unwrap();
        assert_eq!(reg.execute(&intent).await.status, kernel::ObsStatus::Error);
        assert_eq!(
            std::fs::read_to_string(dir.join("replaced.txt")).unwrap(),
            "same bytes"
        );

        // Creation after a new-file preview.
        let intent = attempt("create", "created.txt", "approved");
        reg.preview(&intent).await.expect("new-file preview");
        std::fs::write(dir.join("created.txt"), "appeared").unwrap();
        assert_eq!(reg.execute(&intent).await.status, kernel::ObsStatus::Error);
        assert_eq!(
            std::fs::read_to_string(dir.join("created.txt")).unwrap(),
            "appeared"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn word_count_counts_lines_words_chars() {
        let dir = test_support::scratch("medha-tools");
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let reg = ToolRegistry::with_workspace(sbx, mem_artifacts());

        // Write a test file
        reg.execute(&ToolIntent {
            id: "1".into(),
            tool: "write".into(),
            args: json!({ "path": "test.txt", "content": "hello world\nthis is a test\nthree lines here" }),
        })
        .await;

        // word_count should return correct counts
        let wc = reg
            .execute(&ToolIntent {
                id: "2".into(),
                tool: "read".into(),
                args: json!({ "path": "test.txt", "count": true }),
            })
            .await;
        assert_eq!(wc.status, kernel::ObsStatus::Ok);
        assert_eq!(wc.payload["lines"], 3);
        assert_eq!(wc.payload["words"], 9); // "hello", "world", "this", "is", "a", "test", "three", "lines", "here"
        assert_eq!(wc.payload["chars"], 43); // exact char count including newlines
        assert_eq!(wc.payload["path"], "test.txt");
    }

    // tiny unique-ish suffix without pulling ulid into dev-deps
    fn ulid_like() -> u128 {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    // Minimal in-memory artifact store for tests (read_artifact isn't exercised).
    #[derive(Default)]
    struct MemArtifacts(std::sync::Mutex<HashMap<String, Vec<u8>>>);
    impl kernel::ArtifactStore for MemArtifacts {
        fn put(&self, bytes: &[u8]) -> Result<String, String> {
            let key = format!("{}", bytes.len());
            self.0.lock().unwrap().insert(key.clone(), bytes.to_vec());
            Ok(key)
        }
        fn get(&self, hash: &str, offset: usize, len: Option<usize>) -> Result<Vec<u8>, String> {
            let map = self.0.lock().unwrap();
            let data = map.get(hash).ok_or("not found")?;
            let start = offset.min(data.len());
            let end = len
                .map(|l| (start + l).min(data.len()))
                .unwrap_or(data.len());
            Ok(data[start..end].to_vec())
        }
        fn size(&self, hash: &str) -> Result<usize, String> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(hash)
                .map(|d| d.len())
                .unwrap_or(0))
        }
    }
    fn mem_artifacts() -> Arc<dyn kernel::ArtifactStore> {
        Arc::new(MemArtifacts::default())
    }

    #[tokio::test]
    async fn truncated_lsp_results_spill_losslessly_to_artifacts() {
        let artifacts = mem_artifacts();
        let location = |line| lsp::Location {
            path: std::path::PathBuf::from("src/lib.rs"),
            range: lsp::Range {
                start: lsp::Position { line, character: 0 },
                end: lsp::Position { line, character: 1 },
            },
        };
        let value = lsp_query_value(
            lsp::QueryReport::Ready {
                server: "fake".into(),
                root: std::path::PathBuf::from("."),
                sources: vec!["fake".into()],
                warnings: Vec::new(),
                items: vec![location(0)],
                overflow: vec![location(1)],
                total: 2,
                truncated: true,
            },
            &artifacts,
        )
        .await
        .unwrap();
        let hash = value["artifact_hash"].as_str().expect("artifact hash");
        assert!(artifacts.size(hash).unwrap() > 0);
        assert_eq!(value["items"].as_array().unwrap().len(), 1);
        assert!(value.get("overflow").is_none());
    }

    /// A registry over a fresh jailed workspace, for exercising tools end-to-end.
    pub(super) fn reg_in(dir: &std::path::Path) -> ToolRegistry {
        std::fs::create_dir_all(dir).unwrap();
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(dir).unwrap());
        ToolRegistry::with_workspace(sbx, mem_artifacts())
    }
    pub(super) async fn run(reg: &ToolRegistry, tool: &str, args: Value) -> kernel::Observation {
        reg.execute(&ToolIntent {
            id: "t".into(),
            tool: tool.into(),
            args,
        })
        .await
    }

    /// Each built-in tool, called by the name the model uses, hands the model
    /// its compact view; a tool reached through a router must not lose it.
    #[tokio::test]
    async fn every_registered_file_and_shell_tool_gives_the_model_its_view() {
        let dir = std::env::temp_dir().join(format!("medha-views-{}", ulid_like()));
        let reg = reg_in(&dir);
        let body: String = (1..=2_500).map(|n| format!("line {n}\n")).collect();
        let wrote = run(&reg, "write", json!({ "path": "big.txt", "content": body })).await;
        assert_eq!(
            wrote.model_text.as_deref(),
            Some(format!("Wrote big.txt (2500 lines, {} bytes).", body.len()).as_str())
        );
        let first = run(&reg, "read", json!({ "path": "big.txt" })).await;
        let first = first.model_text.unwrap();
        assert!(
            first.starts_with("1|line 1\n2|line 2\n"),
            "{}",
            &first[..40]
        );
        assert!(
            // The page stops reading at its last line, so the total is unknown.
            first.ends_with("2000|line 2000\n[lines 1-2000; continue with offset=2001]"),
            "{}",
            &first[first.len() - 120..]
        );
        let rest = run(&reg, "read", json!({ "path": "big.txt", "offset": 2001 })).await;
        assert!(rest.model_text.unwrap().ends_with("2500|line 2500\n"));
        let edited = run(
            &reg,
            "edit",
            json!({ "path": "big.txt", "old_string": "line 1200\n", "new_string": "line twelve hundred\n" }),
        )
        .await;
        let edited = edited.model_text.unwrap();
        assert!(
            edited.starts_with("Changed big.txt: +1 -1 lines"),
            "{edited}"
        );
        assert!(edited.len() < 600, "{} bytes", edited.len());
        assert_eq!(
            edited.lines().count(),
            12,
            "summary, two headers, a hunk header, 3+1+1+3 lines: {edited}"
        );
        let shell = run(&reg, "shell.exec", json!({ "command": "echo hi" })).await;
        assert!(
            shell
                .model_text
                .as_deref()
                .is_some_and(|view| view.starts_with("$ echo hi\nexit code: 0")),
            "{:?} {}",
            shell.model_text,
            shell.payload
        );
        let stored = reg.artifacts.as_ref().unwrap().put(b"stored text").unwrap();
        let page = run(&reg, "read", json!({ "hash": stored })).await;
        assert_eq!(page.status, kernel::ObsStatus::Ok, "{}", page.payload);
        assert!(
            page.model_text.is_none(),
            "a stored page keeps its own shape"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Screenshots and image reads are declined, with a reason, for a model
    /// images cannot reach; text reads and models that see are unaffected.
    #[tokio::test]
    async fn a_model_images_cannot_reach_is_not_led_to_them() {
        let dir = std::env::temp_dir().join(format!("medha-sight-{}", ulid_like()));
        let reg = reg_in(&dir);
        std::fs::write(dir.join("page.html"), "<html><h1>hi</h1></html>").unwrap();
        // A real image: the tool identifies the bytes, not the name.
        let png = media::from_rgba(3, 2, &[200; 3 * 2 * 4]).unwrap();
        std::fs::write(dir.join("dot.png"), png).unwrap();

        let seen = run(&reg, "read", json!({ "path": "dot.png" })).await;
        assert_eq!(seen.status, kernel::ObsStatus::Ok, "{}", seen.payload);
        assert_eq!(
            seen.media.len(),
            1,
            "a model that reads images gets the image"
        );

        // What the model is told of `read`: screenshots only if it can see them.
        let offered = |reg: &ToolRegistry| {
            let read = kernel::Executor::specs(reg)
                .into_iter()
                .find(|spec| spec.name == "read")
                .unwrap();
            assert!(
                read.description.contains("`N|text`"),
                "{}",
                read.description
            );
            (
                read.description.contains("screenshot"),
                read.schema["properties"].get("render").is_some(),
            )
        };
        assert_eq!(offered(&reg), (true, true));
        kernel::Executor::images_reach_model(&reg, false);
        assert_eq!(offered(&reg), (false, false));
        for args in [
            json!({ "path": "page.html", "render": true }),
            json!({ "path": "dot.png" }),
        ] {
            let declined = run(&reg, "read", args).await;
            assert_eq!(declined.status, kernel::ObsStatus::Error);
            assert!(declined.media.is_empty(), "no image is made");
            let reason = declined.payload["error"].as_str().unwrap();
            assert!(reason.contains("this model cannot read images"), "{reason}");
        }
        let text = run(&reg, "read", json!({ "path": "page.html" })).await;
        assert_eq!(text.status, kernel::ObsStatus::Ok);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Read output pasted into a file is refused, with its numbers named as the
    /// reason, and the file is left as it was; rows that merely look numbered
    /// are written as they are.
    #[tokio::test]
    async fn read_output_pasted_into_a_write_or_an_edit_is_refused() {
        let dir = std::env::temp_dir().join(format!("medha-pasted-{}", ulid_like()));
        let reg = reg_in(&dir);
        let source = "fn main() {\n    run();\n}\n";
        run(&reg, "write", json!({ "path": "a.rs", "content": source })).await;
        run(&reg, "read", json!({ "path": "a.rs" })).await;

        let pasted = "1|fn main() {\n2|    run();\n3|}\n";
        let wrote = run(&reg, "write", json!({ "path": "b.rs", "content": pasted })).await;
        assert_eq!(wrote.status, kernel::ObsStatus::Error);
        let reason = wrote.payload["error"].as_str().unwrap();
        assert!(
            reason.contains("`content` holds lines copied from a read"),
            "{reason}"
        );
        assert!(reason.ends_with("fn main() {\n    run();\n}"), "{reason}");
        assert!(!dir.join("b.rs").exists());

        let edited = run(
            &reg,
            "edit",
            json!({ "path": "a.rs", "old_string": "    run();\n", "new_string": "2|    run();\n3|}\n" }),
        )
        .await;
        assert_eq!(edited.status, kernel::ObsStatus::Error);
        assert_eq!(std::fs::read_to_string(dir.join("a.rs")).unwrap(), source);

        let rows = "1|alice\n2|bob\n";
        let data = run(
            &reg,
            "write",
            json!({ "path": "rows.txt", "content": rows }),
        )
        .await;
        assert_eq!(data.status, kernel::ObsStatus::Ok, "{}", data.payload);
        assert_eq!(std::fs::read_to_string(dir.join("rows.txt")).unwrap(), rows);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn ranged_read_preserves_crlf_then_edit_roundtrips() {
        let dir = std::env::temp_dir().join(format!("medha-crlf-{}", ulid_like()));
        let reg = reg_in(&dir);
        run(
            &reg,
            "write",
            json!({ "path": "f.txt", "content": "one\r\ntwo\r\nthree\r\n" }),
        )
        .await;

        let r = run(
            &reg,
            "read",
            json!({ "path": "f.txt", "offset": 2, "limit": 1 }),
        )
        .await;
        assert_eq!(r.status, kernel::ObsStatus::Ok);
        assert_eq!(
            r.payload["content"], "two\r\n",
            "CRLF preserved (was LF-normalized)"
        );

        let e = run(
            &reg,
            "edit",
            json!({
                "path": "f.txt", "old_string": "two\r\n", "new_string": "TWO\r\n"
            }),
        )
        .await;
        assert_eq!(
            e.status,
            kernel::ObsStatus::Ok,
            "edit failed: {:?}",
            e.payload
        );
        assert_eq!(
            run(&reg, "read", json!({ "path": "f.txt" })).await.payload["content"],
            "one\r\nTWO\r\nthree\r\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn edit_keeps_crlf_when_new_string_is_lf_only() {
        let dir = std::env::temp_dir().join(format!("medha-crlf3-{}", ulid_like()));
        let reg = reg_in(&dir);
        run(
            &reg,
            "write",
            json!({ "path": "f.txt", "content": "a\r\nb\r\nc\r\n" }),
        )
        .await;
        let e = run(
            &reg,
            "edit",
            json!({
                "path": "f.txt", "old_string": "b\r\n", "new_string": "X\nY\n"
            }),
        )
        .await;
        assert_eq!(e.status, kernel::ObsStatus::Ok, "{:?}", e.payload);
        let out = run(&reg, "read", json!({ "path": "f.txt" })).await.payload["content"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            !out.contains("X\nY") || out.contains("X\r\nY"),
            "no bare LF introduced: {out:?}"
        );
        assert_eq!(out, "a\r\nX\r\nY\r\nc\r\n", "new_string normalized to CRLF");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn edit_is_crlf_tolerant_for_lf_only_needle() {
        let dir = std::env::temp_dir().join(format!("medha-crlf2-{}", ulid_like()));
        let reg = reg_in(&dir);
        run(
            &reg,
            "write",
            json!({ "path": "f.txt", "content": "one\r\ntwo\r\n" }),
        )
        .await;
        let e = run(
            &reg,
            "edit",
            json!({
                "path": "f.txt", "old_string": "one\ntwo", "new_string": "1\n2"
            }),
        )
        .await;
        assert_eq!(
            e.status,
            kernel::ObsStatus::Ok,
            "CRLF-tolerant match failed: {:?}",
            e.payload
        );
        assert_eq!(
            run(&reg, "read", json!({ "path": "f.txt" })).await.payload["content"],
            "1\r\n2\r\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn edit_preview_matches_crlf_tolerant_execution() {
        let dir = std::env::temp_dir().join(format!("medha-crlf-preview-{}", ulid_like()));
        let reg = reg_in(&dir);
        run(
            &reg,
            "write",
            json!({ "path": "f.txt", "content": "one\r\ntwo\r\n" }),
        )
        .await;
        let intent = ToolIntent {
            id: "crlf-preview".into(),
            tool: "edit".into(),
            args: json!({
                "path": "f.txt", "old_string": "one\ntwo", "new_string": "1\n2"
            }),
        };

        let preview = reg.preview(&intent).await.expect("edit preview");
        assert!(!preview.contains("would fail"), "{preview}");
        assert!(
            preview.contains("+1") && preview.contains("+2"),
            "{preview}"
        );
        let observation = reg.execute(&intent).await;
        assert_eq!(observation.status, kernel::ObsStatus::Ok, "{observation:?}");
        assert_eq!(
            run(&reg, "read", json!({ "path": "f.txt" })).await.payload["content"],
            "1\r\n2\r\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The approval card shows the loose edit that will land, the model is told
    /// its copy drifted, and a stale edit in a batch still writes nothing.
    #[tokio::test]
    async fn a_drifted_copy_edits_the_file_the_card_showed() {
        let dir = std::env::temp_dir().join(format!("medha-loose-{}", ulid_like()));
        let reg = reg_in(&dir);
        let file = "def f():\n    x = 1\n    return x\n";
        run(&reg, "write", json!({ "path": "f.py", "content": file })).await;
        let intent = ToolIntent {
            id: "loose".into(),
            tool: "edit".into(),
            args: json!({
                "path": "f.py", "old_string": "x = 1  \nreturn x", "new_string": "x = 2\nreturn x"
            }),
        };
        let preview = reg.preview(&intent).await.expect("edit preview");
        assert!(preview.contains("+    x = 2"), "{preview}");
        let edited = reg.execute(&intent).await;
        assert_eq!(edited.status, kernel::ObsStatus::Ok, "{edited:?}");
        assert_eq!(edited.payload["note"], edit_match::LOOSE_NOTE);
        let read = || async {
            run(&reg, "read", json!({ "path": "f.py" })).await.payload["content"].clone()
        };
        assert_eq!(read().await, "def f():\n    x = 2\n    return x\n");

        let batch = run(
            &reg,
            "edit",
            json!({ "path": "f.py", "edits": [
                { "old_string": "x = 2  ", "new_string": "x = 3" },
                { "old_string": "return y", "new_string": "return 0" }
            ]}),
        )
        .await;
        assert_ne!(batch.status, kernel::ObsStatus::Ok);
        assert_eq!(read().await, "def f():\n    x = 2\n    return x\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn ranged_read_huge_limit_does_not_overflow() {
        let dir = std::env::temp_dir().join(format!("medha-ovf-{}", ulid_like()));
        let reg = reg_in(&dir);
        run(
            &reg,
            "write",
            json!({ "path": "f.txt", "content": "a\nb\nc\n" }),
        )
        .await;
        let r = run(
            &reg,
            "read",
            json!({ "path": "f.txt", "offset": 2, "limit": u64::MAX }),
        )
        .await;
        assert_eq!(
            r.payload["content"], "b\nc\n",
            "saturating end, not wrapped-empty"
        );
        let past = run(
            &reg,
            "read",
            json!({ "path": "f.txt", "offset": 99, "limit": 1 }),
        )
        .await;
        assert_eq!(past.payload["content"], "");
        assert!(
            past.payload["note"]
                .as_str()
                .unwrap_or("")
                .contains("past end")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn edit_rejects_empty_and_noop_old_string() {
        let dir = std::env::temp_dir().join(format!("medha-empty-{}", ulid_like()));
        let reg = reg_in(&dir);
        run(&reg, "write", json!({ "path": "f.txt", "content": "abc" })).await;

        let empty = run(
            &reg,
            "edit",
            json!({
                "path": "f.txt", "old_string": "", "new_string": "X", "replace_all": true
            }),
        )
        .await;
        assert_eq!(
            empty.status,
            kernel::ObsStatus::Error,
            "empty old_string must be rejected"
        );
        assert_eq!(
            run(&reg, "read", json!({ "path": "f.txt" })).await.payload["content"],
            "abc"
        );

        let noop = run(
            &reg,
            "edit",
            json!({
                "path": "f.txt", "old_string": "abc", "new_string": "abc"
            }),
        )
        .await;
        assert_eq!(
            noop.status,
            kernel::ObsStatus::Error,
            "old==new must be rejected"
        );

        let me = run(
            &reg,
            "edit",
            json!({
                "path": "f.txt", "edits": [{ "old_string": "", "new_string": "Y" }]
            }),
        )
        .await;
        assert_eq!(me.status, kernel::ObsStatus::Error);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Some models send every field, unused ones empty; the job they meant must still run.
    #[tokio::test]
    async fn empty_fields_never_pick_another_job_and_an_empty_replacement_still_deletes() {
        let dir = std::env::temp_dir().join(format!("medha-filled-{}", ulid_like()));
        let reg = reg_in(&dir);
        std::fs::write(dir.join("notes.txt"), "keep\ndrop me\n").unwrap();
        run(&reg, "read", json!({ "path": "notes.txt" })).await;
        let edit = json!({
            "path": "notes.txt", "old_string": "drop me\n", "new_string": "",
            "edits": [], "content": "", "replace_all": false
        });
        let edited = run(&reg, "edit", edit).await;
        assert_eq!(edited.status, kernel::ObsStatus::Ok, "{}", edited.payload);
        assert_eq!(
            std::fs::read_to_string(dir.join("notes.txt")).unwrap(),
            "keep\n"
        );
        let listed = run(&reg, "ls", json!({ "path": ".", "depth": null })).await;
        assert_eq!(listed.status, kernel::ObsStatus::Ok, "{}", listed.payload);
        assert!(
            listed.payload.get("tree").is_none(),
            "a null depth is a flat list"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_blank_hash_beside_a_path_still_reads_the_file() {
        let dir = std::env::temp_dir().join(format!("medha-read-blank-hash-{}", ulid_like()));
        let reg = reg_in(&dir);
        std::fs::write(dir.join("notes.txt"), "kept\n").unwrap();
        for hash in ["", "unused"] {
            let obs = run(&reg, "read", json!({ "path": "notes.txt", "hash": hash })).await;
            assert_eq!(
                obs.status,
                kernel::ObsStatus::Ok,
                "{hash:?}: {}",
                obs.payload
            );
            assert!(
                obs.payload.to_string().contains("kept"),
                "{hash:?}: {}",
                obs.payload
            );
        }
        let real = "0".repeat(64);
        let obs = run(&reg, "read", json!({ "path": "notes.txt", "hash": real })).await;
        assert!(
            obs.status != kernel::ObsStatus::Ok && !obs.payload.to_string().contains("kept"),
            "a real hash still reads stored output, not the file: {}",
            obs.payload
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn read_pages_a_document_and_names_a_binary_file() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("medha-read-documents-{}", ulid_like()));
        let reg = reg_in(&dir);
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer
            .start_file(
                "word/document.xml",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        let paragraphs: String = (1..=3)
            .map(|n| format!("<w:p><w:r><w:t>paragraph {n}</w:t></w:r></w:p>"))
            .collect();
        writer
            .write_all(
                format!("<w:document xmlns:w=\"w\"><w:body>{paragraphs}</w:body></w:document>")
                    .as_bytes(),
            )
            .unwrap();
        std::fs::write(
            dir.join("report.docx"),
            writer.finish().unwrap().into_inner(),
        )
        .unwrap();
        let page = run(
            &reg,
            "read",
            json!({ "path": "report.docx", "offset": 2, "limit": 1 }),
        )
        .await;
        assert_eq!(page.status, kernel::ObsStatus::Ok, "{}", page.payload);
        assert_eq!(page.payload["content"], "paragraph 2\n");
        assert_eq!(page.payload["total_lines"], 3);
        assert_eq!(page.payload["has_more"], true);
        assert_eq!(page.payload["extracted_from"], "Word document");

        // The kernel runs this check before any write: extracted text written back over the document is refused...
        let write = |args: Value| ToolIntent {
            id: "w".into(),
            tool: "write".into(),
            args,
        };
        let refused = kernel::Executor::mutation_preflight(
            &reg,
            &write(json!({ "path": "report.docx", "content": "paragraph 2\n" })),
        )
        .await
        .expect("plain text over a .docx is refused before it runs");
        assert!(
            refused.payload.to_string().contains("would destroy it"),
            "{}",
            refused.payload
        );
        // ...while making documents stays open: a new PDF, and the script that builds a .docx.
        for (path, content) in [
            ("new.pdf", "%PDF-1.4\n"),
            ("make_report.py", "import docx\n"),
        ] {
            let args = json!({ "path": path, "content": content });
            assert!(
                kernel::Executor::mutation_preflight(&reg, &write(args.clone()))
                    .await
                    .is_none(),
                "{path} must not be refused"
            );
            let made = run(&reg, "write", args).await;
            assert_eq!(
                made.status,
                kernel::ObsStatus::Ok,
                "{path}: {}",
                made.payload
            );
        }

        std::fs::write(dir.join("logo.bin"), b"\x89PNG\r\n\x1a\n\xff\xfe\x00").unwrap();
        let binary = run(&reg, "read", json!({ "path": "logo.bin" })).await;
        let said = binary.payload.to_string();
        assert!(said.contains("binary file (PNG image, 11 bytes)"), "{said}");
        assert!(!said.contains("UTF-8"), "{said}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// CI has Git Bash, so shell.exec never reached PowerShell there; a laptop without it got only PowerShell.
    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_loads_and_finds_programs_with_the_shell_environment() {
        let powershell = sandbox::exec::WindowsShellCandidates::probe()
            .powershell
            .expect("Windows ships PowerShell");
        let (program, args) = sandbox::exec::WinShell::PowerShell(powershell)
            .argv("Get-Command cmd.exe -ErrorAction Stop | Out-Null; Write-Output ok");
        let output = tokio::process::Command::new(program)
            .args(args)
            .env_clear()
            .envs(shell_env())
            .output()
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "ok",
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn shell_fast_command_completes_inline() {
        let dir = std::env::temp_dir().join(format!("medha-sh-fast-{}", ulid_like()));
        let reg = reg_in(&dir);
        let obs = run(&reg, "shell.exec", json!({ "command": "printf hi" })).await;
        assert_eq!(obs.status, kernel::ObsStatus::Ok);
        assert_eq!(obs.payload["exit_code"].as_i64(), Some(0));
        assert_eq!(obs.payload["stdout"], "hi");
        assert!(
            obs.payload.get("task_id").is_none(),
            "fast command should not promote"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Only a command that may write starts the verifier; a reader that finds nothing or times out does not.
    #[cfg(unix)]
    #[tokio::test]
    async fn shell_readers_never_count_as_changes_whatever_their_outcome() {
        use kernel::Executor;
        let dir = std::env::temp_dir().join(format!("medha-sh-changed-{}", ulid_like()));
        let reg = reg_in(&dir);
        std::fs::write(dir.join("log.txt"), "present\n").unwrap();
        for (args, changed) in [
            (json!({ "command": "grep -q ABSENT log.txt" }), false),
            (json!({ "command": "grep present log.txt" }), false),
            (json!({ "command": "cat missing.txt" }), false),
            (
                json!({ "command": "tail -f log.txt", "timeout_s": 1 }),
                false,
            ),
            (json!({ "command": "printf x > made.txt" }), true),
            (json!({ "command": "sh -c 'exit 7'" }), true),
        ] {
            let obs = run(&reg, "shell.exec", args.clone()).await;
            assert_eq!(
                reg.changed_files("shell.exec", &obs),
                changed,
                "{args} {obs:?}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A prompt on the terminal ends the command at once and names the way forward.
    #[cfg(unix)]
    #[tokio::test]
    async fn shell_terminal_prompt_fails_fast_with_a_next_step() {
        let dir = std::env::temp_dir().join(format!("medha-sh-tty-{}", ulid_like()));
        let reg = reg_in(&dir);
        let started = std::time::Instant::now();
        let obs = run(
            &reg,
            "shell.exec",
            json!({ "command": "read -r answer </dev/tty", "timeout_s": 30 }),
        )
        .await;
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_ne!(obs.payload["exit_code"].as_i64(), Some(0), "{obs:?}");
        assert_eq!(obs.payload["next_step"], shell_hints::TERMINAL_PROMPT);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn network_failure_hint_is_actionable_without_claiming_causality() {
        let hint = network_disabled_hint(true, "", "getaddrinfo ENOTFOUND registry.example")
            .expect("a resolver-shaped failure in a no-network sandbox needs context");
        assert!(hint.contains("network access"));
        assert!(hint.contains("network=true"));
        assert!(hint.contains("may also have another cause"));

        assert_eq!(
            network_disabled_hint(false, "", "getaddrinfo ENOTFOUND registry.example"),
            None,
            "never show the hint when the backend is not denying network"
        );
        assert_eq!(
            network_disabled_hint(true, "", "compiler: syntax error"),
            None,
            "unrelated failures must stay uncluttered"
        );
        // A masked zero exit does not suppress the signal — the marker carries it.
        assert!(
            network_disabled_hint(true, "npm error code ENOTFOUND\nexit=0", "").is_some(),
            "a resolver marker signals even when the exit code was masked to 0"
        );
    }

    #[test]
    fn take_net_denied_strips_the_marker_and_tolerates_non_objects() {
        let mut obj = json!({ "exit_code": 1, "_net_denied": true });
        assert!(take_net_denied(&mut obj));
        assert!(
            obj.get(NET_DENIED).is_none(),
            "the marker must be stripped so the model never sees it"
        );

        let mut without = json!({ "exit_code": 0 });
        assert!(!take_net_denied(&mut without));

        // A non-object payload has no marker and must not panic.
        let mut array = json!(["stdout only"]);
        assert!(!take_net_denied(&mut array));
        let mut string = json!("plain");
        assert!(!take_net_denied(&mut string));
    }

    #[tokio::test]
    async fn completed_shell_output_is_bounded_inspectable_and_explicitly_removable() {
        let dir = std::env::temp_dir().join(format!("medha-sh-recent-{}", ulid_like()));
        let reg = reg_in(&dir);
        let obs = run(&reg, "shell.exec", json!({ "command": "printf recent" })).await;
        assert_eq!(obs.status, kernel::ObsStatus::Ok);

        let list = run(&reg, "task.output", json!({})).await;
        let tasks = list.payload["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1, "{:?}", list.payload);
        assert_eq!(tasks[0]["status"], "exited");
        let id = tasks[0]["task_id"].as_str().unwrap();

        let output = run(&reg, "task.output", json!({ "task_id": id })).await;
        assert_eq!(output.status, kernel::ObsStatus::Ok);
        assert_eq!(output.payload["stdout"], "recent");

        let removed = run(
            &reg,
            "task.control",
            json!({ "op": "remove", "task_id": id }),
        )
        .await;
        assert_eq!(removed.status, kernel::ObsStatus::Ok);
        assert_eq!(removed.payload["removed"], true);
        let missing = run(&reg, "task.output", json!({ "task_id": id })).await;
        assert_eq!(missing.status, kernel::ObsStatus::Error);
        assert!(
            run(&reg, "task.output", json!({})).await.payload["tasks"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn task_admission_and_recent_output_stay_bounded_under_fifty_thousand_results() {
        let limits = TaskLimits {
            max_active: 2,
            max_recent: 32,
            max_recent_bytes: 4096,
            recent_ttl: std::time::Duration::from_secs(60),
        };
        let table = Arc::new(TaskTable::with_limits(limits));

        let first = table
            .reserve(&"x".repeat(MAX_TASK_COMMAND_BYTES * 2))
            .unwrap();
        let second = table.reserve("second").unwrap();
        let full = table
            .reserve("must-not-spawn")
            .err()
            .expect("third reservation exceeded the configured cap");
        assert!(full.contains("2/2 active"), "{full}");
        {
            let state = table
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(state.reservations.len(), 2);
            assert!(
                state
                    .reservations
                    .values()
                    .all(|command| command.len() <= MAX_TASK_COMMAND_BYTES + 32)
            );
        }
        drop(first);
        let replacement = table.reserve("replacement").unwrap();
        drop(replacement);
        drop(second);

        for n in 0..50_000 {
            table.remember(
                format!("synthetic-{n}"),
                CompletedTask {
                    command: "true".into(),
                    exit_code: Some(0),
                    stdout: format!("{n:05}-{}", "o".repeat(120)),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    status: TerminalTaskStatus::Exited,
                    finished_at: std::time::Instant::now(),
                    unread: None,
                },
            );
        }

        let state = table
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(state.reservations.is_empty());
        assert!(state.active.is_empty());
        assert!(state.recent.len() <= limits.max_recent);
        assert!(state.recent_bytes <= limits.max_recent_bytes);
        assert!(state.recent.contains_key("synthetic-49999"));
        assert!(!state.recent.contains_key("synthetic-0"));
    }

    #[test]
    fn expired_terminal_tasks_are_evicted_on_the_next_table_operation() {
        let table = TaskTable::with_limits(TaskLimits {
            max_active: 1,
            max_recent: 4,
            max_recent_bytes: 1024,
            recent_ttl: std::time::Duration::from_secs(1),
        });
        table.remember(
            "old".into(),
            CompletedTask {
                command: "true".into(),
                exit_code: Some(0),
                stdout: "old".into(),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                status: TerminalTaskStatus::Exited,
                finished_at: std::time::Instant::now() - std::time::Duration::from_secs(2),
                unread: None,
            },
        );
        assert!(table.list().is_empty());
        let state = table
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(state.recent_bytes, 0);
        assert!(state.recent_lru.is_empty());
    }

    #[tokio::test]
    async fn shell_background_request_is_rejected_before_spawn() {
        let dir = std::env::temp_dir().join(format!("medha-sh-bg-{}", ulid_like()));
        let reg = reg_in(&dir);
        let marker = dir.join("must-not-exist");
        let started = run(
            &reg,
            "shell.exec",
            json!({
                "command": format!("touch {}", marker.display()),
                "background": true
            }),
        )
        .await;
        assert_eq!(started.status, kernel::ObsStatus::Error);
        assert!(
            started.payload.to_string().contains("background"),
            "{:?}",
            started.payload
        );
        assert!(
            !marker.exists(),
            "rejected background command still spawned"
        );
        let zero = run(
            &reg,
            "shell.exec",
            json!({
                "command": format!("touch {}", marker.display()),
                "timeout_s": 0
            }),
        )
        .await;
        assert_eq!(zero.status, kernel::ObsStatus::Error);
        assert!(!marker.exists(), "invalid timeout still spawned a command");
        let shell_spec = reg
            .specs()
            .into_iter()
            .find(|spec| spec.name == "shell.exec")
            .unwrap();
        assert!(shell_spec.schema["properties"].get("background").is_some());
        assert_eq!(
            shell_spec.schema["properties"]["timeout_s"]["maximum"],
            SHELL_TIMEOUT_MAX_SECS
        );
        let list = run(&reg, "task.output", json!({})).await;
        assert!(list.payload["tasks"].as_array().unwrap().is_empty());
        assert_eq!(
            task_wait_secs(&json!({ "task_id": "t1", "wait_s": 600 })),
            300
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Runs commands unjailed but reports the net-denying posture, so the
    /// escalation path can be exercised without a real jail (which the CI box
    /// may not be able to build) and without touching the network.
    /// Fixtures for the net-denial escalation tests, which are unix-only because
    /// only unix has a jail to be denied by. Gated with them so Windows does not
    /// compile a backend nothing constructs.
    #[cfg(unix)]
    struct NetDenyingBackend;

    #[async_trait]
    #[cfg(unix)]
    impl sandbox::exec::ExecBackend for NetDenyingBackend {
        fn build_command(
            &self,
            req: &sandbox::exec::ExecRequest,
        ) -> Result<tokio::process::Command, sandbox::exec::ExecError> {
            sandbox::exec::HostBackend.build_command(req)
        }
        fn label(&self) -> &str {
            "host"
        }
        fn denies_network(&self, _req: &sandbox::exec::ExecRequest) -> bool {
            true
        }
    }

    #[cfg(unix)]
    fn reg_net_denied(dir: &std::path::Path) -> ToolRegistry {
        std::fs::create_dir_all(dir).unwrap();
        let sbx = WorkspaceSandbox::new_jailed(dir)
            .unwrap()
            .with_exec_backend(Arc::new(NetDenyingBackend));
        ToolRegistry::with_workspace(Arc::new(sbx), mem_artifacts())
    }

    /// The reported bug: a package manager reports one resolver failure, then
    /// sleeps in a retry backoff far longer than the deadline. It must be cut
    /// short and escalated, not sat on until the timeout.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_stuck_on_a_denied_resolver_escalates_without_waiting_out_the_deadline() {
        let dir = std::env::temp_dir().join(format!("medha-sh-netstall-{}", ulid_like()));
        let reg = reg_net_denied(&dir);
        let started = std::time::Instant::now();
        let obs = run(
            &reg,
            "shell.exec",
            json!({
                "command": "echo 'getaddrinfo ENOTFOUND registry.example' >&2; sleep 45",
                "timeout_s": 45
            }),
        )
        .await;
        assert_eq!(obs.status, kernel::ObsStatus::Error);
        assert!(obs.net_denied, "a grant must be offered: {:?}", obs.payload);
        assert_eq!(obs.payload["net_blocked"], true, "{:?}", obs.payload);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "escalated only after {:?}; the point is not to wait out the deadline",
            started.elapsed()
        );
        assert!(reg.background_tasks().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A command that logs a failed optional fetch and keeps working must not be
    /// killed for a grant it never needed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_that_keeps_working_after_a_resolver_failure_is_left_alone() {
        let dir = std::env::temp_dir().join(format!("medha-sh-network-{}", ulid_like()));
        let reg = reg_net_denied(&dir);
        let obs = run(
            &reg,
            "shell.exec",
            json!({
                "command": "echo 'getaddrinfo ENOTFOUND optional.example' >&2; \
                            for i in 1 2 3 4 5 6 7 8; do echo step $i; sleep 1; done; echo done",
                "timeout_s": 30
            }),
        )
        .await;
        assert_eq!(obs.status, kernel::ObsStatus::Ok, "{:?}", obs.payload);
        assert_eq!(obs.payload["exit_code"], 0);
        assert!(
            obs.payload["stdout"]
                .as_str()
                .unwrap_or_default()
                .contains("done"),
            "the command was cut short: {:?}",
            obs.payload
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Silence at a deadline is not evidence of denied networking.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_timeout_under_a_net_denying_box_does_not_invent_a_network_failure() {
        let dir = std::env::temp_dir().join(format!("medha-sh-netpipe-{}", ulid_like()));
        let reg = reg_net_denied(&dir);
        let obs = run(
            &reg,
            "shell.exec",
            json!({
                "command": "(echo 'getaddrinfo ENOTFOUND registry.example' >&2; sleep 30) 2>&1 | tail -5",
                "timeout_s": 2
            }),
        )
        .await;
        assert_eq!(obs.status, kernel::ObsStatus::Error);
        assert_eq!(obs.payload["timed_out"], true, "{:?}", obs.payload);
        assert!(
            obs.payload["stderr"]
                .as_str()
                .unwrap_or_default()
                .is_empty()
                && !obs.payload["stdout"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("ENOTFOUND"),
            "premise of this test is that the pipe hid the error: {:?}",
            obs.payload
        );
        assert!(
            !obs.net_denied,
            "a timeout alone must not request network access"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The same timeout on a box that permits network is just a timeout.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_timeout_without_a_net_denying_box_offers_nothing() {
        let dir = std::env::temp_dir().join(format!("medha-sh-nonet-{}", ulid_like()));
        let reg = reg_in(&dir);
        let obs = run(
            &reg,
            "shell.exec",
            json!({ "command": "sleep 30", "timeout_s": 1 }),
        )
        .await;
        assert_eq!(obs.status, kernel::ObsStatus::Error);
        assert!(!obs.net_denied, "no grant is on offer when network is open");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_timeout_kills_and_settles_the_whole_tree_before_error() {
        let dir = std::env::temp_dir().join(format!("medha-sh-timeout-{}", ulid_like()));
        let marker = dir.join("survived");
        let reg = reg_in(&dir);
        let obs = run(
            &reg,
            "shell.exec",
            json!({
                "command": format!("(sleep 2; touch {}) & wait", marker.display()),
                "timeout_s": 1
            }),
        )
        .await;
        assert_eq!(obs.status, kernel::ObsStatus::Error);
        assert_eq!(obs.payload["timed_out"], true, "{:?}", obs.payload);
        assert!(reg.background_tasks().is_empty());
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert!(!marker.exists(), "timed-out process tree kept mutating");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_success_lets_a_redirected_background_child_live_on_untracked() {
        let dir = std::env::temp_dir().join(format!("medha-sh-daemon-{}", ulid_like()));
        let marker = dir.join("survived");
        let reg = reg_in(&dir);
        let obs = run(
            &reg,
            "shell.exec",
            json!({
                "command": format!(
                    "(sleep 1; touch {}) >/dev/null 2>&1 &",
                    marker.display()
                ),
                "timeout_s": 5
            }),
        )
        .await;
        assert_eq!(obs.status, kernel::ObsStatus::Ok, "{:?}", obs.payload);
        assert!(reg.background_tasks().is_empty());
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        assert!(
            marker.exists(),
            "a redirected background child was stopped with its command"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_shell_exec_kills_and_unregisters_the_task() {
        let dir = std::env::temp_dir().join(format!("medha-sh-cancel-{}", ulid_like()));
        let marker = dir.join("survived");
        let reg = Arc::new(reg_in(&dir));
        let fut = run(
            &reg,
            "shell.exec",
            json!({
                "command": format!("(sleep 1; touch {}) & wait", marker.display()),
                "timeout_s": 30
            }),
        );
        // Timeout drops the tool future exactly as the kernel does after its
        // cancellation settle window.
        let _ = tokio::time::timeout(std::time::Duration::from_millis(200), fut).await;
        let list = run(&reg, "task.output", json!({})).await;
        let tasks = list.payload["tasks"].as_array().unwrap();
        assert_eq!(
            tasks.len(),
            0,
            "cancelled shell.exec must unregister its killed task: {:?}",
            list.payload
        );
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        assert!(
            !marker.exists(),
            "dropped shell future left a mutating child"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn task_kill_does_not_wait_behind_the_task_mutation_lane() {
        use kernel::Executor;
        let dir = test_support::scratch("medha-task-kill-lane");
        let reg = reg_in(&dir);
        assert_eq!(
            reg.mutation_key(&ToolIntent {
                id: "kill".into(),
                tool: "task.control".into(),
                args: json!({ "op": "kill", "task_id": "t1" }),
            }),
            None,
            "a kill must remain callable while shell.exec owns the mutation lease"
        );
    }

    #[test]
    fn per_tool_timeouts_exceed_the_default_for_long_runners() {
        let default = TOOL_TIMEOUT;
        assert_eq!(
            WordCount { sbx: mk_sbx() }.timeout(&json!({})),
            Some(default)
        );
        // shell.exec self-manages a bounded kill-and-settle deadline → no outer cap.
        assert_eq!(
            ShellExec::new(mk_sbx(), Arc::new(TaskTable::default())).timeout(&json!({})),
            None
        );
        assert!(
            Diagnostics { sbx: mk_sbx() }.timeout(&json!({})).unwrap() > default,
            "diagnostics must exceed 60s"
        );
        assert_eq!(
            Diagnostics { sbx: mk_sbx() }.blast_radius(),
            BlastRadius::IrreversibleLocal,
            "project build scripts must never bypass the human gate as a read"
        );
    }

    /// Never written through, so it roots at the existing temp folder instead of creating one.
    fn mk_sbx() -> Arc<WorkspaceSandbox> {
        Arc::new(WorkspaceSandbox::new_jailed(std::env::temp_dir()).unwrap())
    }

    #[tokio::test]
    async fn concurrent_edits_to_one_file_both_apply() {
        let dir = std::env::temp_dir().join(format!("medha-p04-{}", ulid_like()));
        let reg = Arc::new(reg_in(&dir));
        run(
            &reg,
            "write",
            json!({ "path": "f.txt", "content": "alpha beta" }),
        )
        .await;

        let (a, b) = (reg.clone(), reg.clone());
        let e1 = tokio::spawn(async move {
            run(
                &a,
                "edit",
                json!({ "path": "f.txt", "old_string": "alpha", "new_string": "A" }),
            )
            .await
        });
        let absolute_alias = dir.join("f.txt").to_string_lossy().into_owned();
        let e2 = tokio::spawn(async move {
            run(
                &b,
                "edit",
                json!({ "path": absolute_alias, "old_string": "beta", "new_string": "B" }),
            )
            .await
        });
        let (r1, r2) = (e1.await.unwrap(), e2.await.unwrap());
        assert_eq!(r1.status, kernel::ObsStatus::Ok);
        assert_eq!(r2.status, kernel::ObsStatus::Ok);

        let out = run(&reg, "read", json!({ "path": "f.txt" })).await.payload["content"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(out, "A B", "both edits applied, neither lost: {out:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn glob_star_does_not_cross_slash() {
        let dir = std::env::temp_dir().join(format!("medha-glob-{}", ulid_like()));
        let reg = reg_in(&dir);
        run(&reg, "write", json!({ "path": "top.rs", "content": "" })).await;
        run(
            &reg,
            "write",
            json!({ "path": "src/main.rs", "content": "" }),
        )
        .await;

        let shallow = run(&reg, "glob", json!({ "pattern": "*.rs" })).await;
        let m = shallow.payload["matches"].as_array().unwrap();
        assert!(m.iter().any(|v| v == "top.rs"), "matches top-level");
        assert!(
            !m.iter().any(|v| v == "src/main.rs"),
            "* must not descend into src/"
        );

        let deep = run(&reg, "glob", json!({ "pattern": "**/*.rs" })).await;
        let m = deep.payload["matches"].as_array().unwrap();
        assert!(m.iter().any(|v| v == "src/main.rs"), "** spans directories");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn skill_registry_exposes_a_consistent_skill_capability_set() {
        use kernel::Executor;

        let dir = std::env::temp_dir().join(format!("medha-skills-reg-{}", ulid_like()));
        let project = dir.join("project");
        std::fs::create_dir_all(project.join("nested-loader")).unwrap();
        std::fs::write(
            project.join("nested-loader").join("SKILL.md"),
            "---\nname = \"nested-loader\"\ndescription = \"Loads another skill\"\nrequired_tools = [\"skill\"]\n---\nbody",
        )
        .unwrap();

        let cache = dir.join("scans");
        let store = Arc::new(
            SkillStore::new(project.canonicalize().unwrap(), Some(dir.join("user")))
                .with_project_source(Arc::new(move |_, _| Some(cache.clone()))),
        );
        let mut reg = ToolRegistry::new();
        reg.register_skills(store);
        let names = reg.tool_names();
        assert!(names.contains("skill") && names.contains("skill.save"));

        let obs = reg
            .execute(&ToolIntent {
                id: "load".into(),
                tool: "skill".into(),
                args: json!({ "name": "nested-loader" }),
            })
            .await;
        assert_eq!(obs.status, kernel::ObsStatus::Ok);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn clarify_parse_validates_bounds() {
        let ok = json!({ "questions": [
            { "question": "Which DB?", "header": "DB", "options": [
                { "label": "Postgres", "recommended": true }, { "label": "SQLite" } ] },
            { "question": "Extras?", "multi_select": true, "options": [
                { "label": "Auth" }, { "label": "Cache" }, { "label": "Queue" } ] }
        ]});
        let qs = Clarify::parse_questions(&ok).expect("valid");
        assert_eq!(qs.len(), 2);
        assert!(qs[0].options[0].recommended, "recommended flag parsed");
        assert!(!qs[0].multi_select, "default single-select");
        assert!(qs[1].multi_select, "multi_select parsed");
        let many = json!({ "questions": (0..5).map(|i| json!({
            "question": format!("q{i}"), "options": [{"label":"a"},{"label":"b"}] })).collect::<Vec<_>>() });
        assert!(Clarify::parse_questions(&many).is_err());
        let thin = json!({ "questions": [ { "question": "x", "options": [ {"label":"only"} ] } ] });
        assert!(Clarify::parse_questions(&thin).is_err());
    }

    #[test]
    fn clarify_truncates_more_than_five_options() {
        let args = json!({ "questions": [ { "question": "Which?", "options": [
            {"label":"a"},{"label":"b"},{"label":"c"},{"label":"d"},{"label":"e"},{"label":"f"} ] } ]});
        let qs = Clarify::parse_questions(&args).expect("6 options truncates, not errors");
        assert_eq!(qs[0].options.len(), 5);
    }

    #[test]
    fn clarify_accepts_double_encoded_questions() {
        let inner =
            r#"[{"question":"Which DB?","options":[{"label":"Postgres"},{"label":"SQLite"}]}]"#;
        let args = json!({ "questions": inner });
        let qs = Clarify::parse_questions(&args).expect("stringified questions parse");
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0].options.len(), 2);
    }

    #[test]
    fn clarify_never_times_out() {
        let tool = Clarify {
            asker: Arc::new(Mutex::new(None)),
        };
        assert!(
            tool.timeout(&json!({})).is_none(),
            "clarify must wait indefinitely for the user"
        );
    }

    #[tokio::test]
    async fn clarify_without_an_asker_reports_skipped_never_blocks() {
        let tool = Clarify {
            asker: Arc::new(Mutex::new(None)),
        };
        let out = tool
            .execute(&json!({ "questions": [
                { "question": "pick", "options": [{"label":"a"},{"label":"b"}] } ] }))
            .await
            .expect("ok");
        assert_eq!(out.get("skipped").and_then(Value::as_bool), Some(true));
    }

    /// Delivery for the agent tests. Every spawn is asynchronous, so a control
    /// without an outbox refuses all of them.
    ///
    /// It records rather than discards: a stub that always returns nothing
    /// cannot tell a delivered report from a lost one, which is the distinction
    /// these tests exist to pin.
    #[derive(Default)]
    struct TestOutbox {
        finished: Mutex<Vec<(ulid::Ulid, orchestrator::AgentResult)>>,
        steps: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl orchestrator::Outbox for TestOutbox {
        async fn dispatched(&self, _dispatch: &orchestrator::Dispatch) -> bool {
            true
        }
        async fn finished(
            &self,
            dispatch: &orchestrator::Dispatch,
            result: &orchestrator::AgentResult,
        ) -> bool {
            self.finished
                .lock()
                .unwrap()
                .push((dispatch.parent, result.clone()));
            true
        }
        async fn delivered(&self, parent: ulid::Ulid, dispatch: ulid::Ulid) {
            self.finished.lock().unwrap().retain(|(owner, result)| {
                *owner != parent || result.dispatch != dispatch.to_string()
            });
        }
        async fn undelivered(&self, parent: ulid::Ulid) -> Vec<orchestrator::AgentResult> {
            self.finished
                .lock()
                .unwrap()
                .iter()
                .filter(|(owner, _)| *owner == parent)
                .map(|(_, result)| result.clone())
                .collect()
        }
        async fn transcript(&self, _child: ulid::Ulid) -> orchestrator::Transcript {
            orchestrator::Transcript {
                steps: self.steps.lock().unwrap().clone(),
                trust: kernel::TrustLabel::Web,
            }
        }
        async fn recorded(
            &self,
            _parent: ulid::Ulid,
            _dispatch: ulid::Ulid,
            _agent: &str,
            _child: ulid::Ulid,
            _patch: &orchestrator::Patch,
        ) -> bool {
            true
        }
        async fn applied(&self, _parent: ulid::Ulid, _dispatch: ulid::Ulid) {}
        async fn unapplied(&self, _parent: ulid::Ulid) -> Vec<orchestrator::Pending> {
            Vec::new()
        }
        async fn reap_abandoned(&self, _parent: ulid::Ulid) -> usize {
            0
        }
    }

    /// A runner that reports what the child was actually given, so the wiring
    /// from tool arguments through to a narrowed executor is covered end to end.
    struct EchoRunner {
        saw: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl orchestrator::ChildRunner for EchoRunner {
        async fn run(
            &self,
            run: orchestrator::ChildRun,
        ) -> Result<orchestrator::ChildOutcome, String> {
            let tools: Vec<String> = run.executor.specs().into_iter().map(|s| s.name).collect();
            *self.saw.lock().unwrap() = tools.clone();
            Ok(orchestrator::ChildOutcome {
                status: orchestrator::AgentStatus::Completed,
                summary: format!("saw {} tool(s): {}", tools.len(), tools.join(",")),
                turns: 1,
                tool_calls: 0,
                trust: kernel::TrustLabel::Tool,
            })
        }
    }

    /// The same, plus the outbox, for tests that assert on what is delivered.
    fn registry_with_outbox() -> (Arc<ToolRegistry>, Arc<TestOutbox>, ulid::Ulid) {
        let outbox = Arc::new(TestOutbox::default());
        let mut registry = ToolRegistry::default();
        let control = Arc::new(
            orchestrator::AgentControl::new(
                Arc::new(EchoRunner {
                    saw: Arc::new(Mutex::new(Vec::new())),
                }),
                tokio_util::sync::CancellationToken::new(),
            )
            .with_outbox(outbox.clone()),
        );
        registry.register_agents(control, 8);
        let parent = registry.agent_parent_handle();
        let owner = ulid::Ulid::new();
        *registry.agent_session_handle().lock().unwrap() = Some(owner);
        let registry = Arc::new(registry);
        let parent_executor: Arc<dyn kernel::Executor> = registry.clone();
        *parent.lock().unwrap() = Some(Arc::downgrade(&parent_executor));
        (registry, outbox, owner)
    }

    async fn call(registry: &ToolRegistry, tool: &str, args: Value) -> Value {
        let observation = registry
            .execute(&kernel::ToolIntent {
                id: "i1".into(),
                tool: tool.into(),
                args,
            })
            .await;
        assert_eq!(observation.status, kernel::ObsStatus::Ok, "{observation:?}");
        observation.payload
    }

    /// Asked through the executor, because that is who the kernel asks.
    ///
    /// Delegating is consequential — real spend, and it can start a writer — so
    /// it keeps its approval card. But it writes nothing to the shared tree, and
    /// the default derived a mutation key from that blast radius, which held
    /// `mutation_serial` and a durable cross-process lease for the whole
    /// admission including a writer's `git worktree add`. Every other session's
    /// mutating tool waited through it, a second process blocked on the lease,
    /// and two spawns could never overlap. It is also what made a blocking spawn
    /// impossible: holding the writer lane across a child's run deadlocks the
    /// first thing that child writes.
    #[tokio::test]
    async fn delegating_is_gated_but_never_holds_the_writer_lane() {
        let (registry, _outbox, _owner) = registry_with_outbox();
        let intent = kernel::ToolIntent {
            id: "x".into(),
            tool: "agent.spawn".into(),
            args: json!({ "objective": "anything" }),
        };
        assert_eq!(
            registry.blast_radius("agent.spawn"),
            Some(kernel::BlastRadius::ReversibleLocal),
            "delegation must still raise an approval card"
        );
        assert_eq!(
            kernel::Executor::mutation_key(registry.as_ref(), &intent),
            None,
            "the worktree has its own structure lock and the dispatch record is \
             ordered by the event log, so nothing here needs the writer lane"
        );
    }

    /// The point of the blocking form: the answer comes back on the call that
    /// asked for it, so a caller that cannot continue without it does not have to
    /// compose a spawn and a wait correctly to get one.
    #[tokio::test]
    async fn a_waited_spawn_answers_on_the_call_that_asked() {
        let (registry, _outbox, _owner) = registry_with_outbox();
        let out = call(
            &registry,
            "agent.spawn",
            json!({ "objective": "count the tests", "name": "counter", "wait": true }),
        )
        .await;

        assert_eq!(out.get("waited").and_then(Value::as_bool), Some(true));
        let reports = out
            .get("reports")
            .and_then(Value::as_array)
            .expect("a waited spawn carries the answer, not a promise of one");
        assert_eq!(reports.len(), 1, "got {out}");
        assert_eq!(
            reports[0].get("agent").and_then(Value::as_str),
            Some("counter")
        );
        assert!(reports[0].get("report").is_some());
        // Acknowledged through the observation, never here: execution precedes
        // the durable append, and acknowledging early loses a report on a crash.
        assert!(
            out.get(orchestrator::REPORT_ACKS_FIELD)
                .and_then(Value::as_array)
                .is_some_and(|acks| !acks.is_empty()),
            "the report has to be marked delivered by the append, or it arrives twice"
        );
    }

    #[tokio::test]
    async fn an_unwaited_spawn_still_returns_at_once() {
        let (registry, _outbox, _owner) = registry_with_outbox();
        let out = call(
            &registry,
            "agent.spawn",
            json!({ "objective": "count the tests", "name": "counter" }),
        )
        .await;
        assert_eq!(out.get("status").and_then(Value::as_str), Some("running"));
        assert!(
            out.get("reports").is_none(),
            "the default must not hold the turn: {out}"
        );
    }

    #[tokio::test]
    async fn waiting_hands_back_the_reports_it_waited_for() {
        let (registry, _outbox, _owner) = registry_with_outbox();
        call(
            &registry,
            "agent.spawn",
            json!({ "objective": "count the tests", "name": "counter" }),
        )
        .await;

        let waited = call(
            &registry,
            "agent",
            json!({ "action": "wait", "timeout_seconds": 5 }),
        )
        .await;
        assert_eq!(
            waited.get("timed_out").and_then(Value::as_bool),
            Some(false)
        );
        let reports = waited
            .get("reports")
            .and_then(Value::as_array)
            .expect("a settled wait carries the answers, not a promise of them");
        assert_eq!(reports.len(), 1, "got {waited}");
        assert_eq!(
            reports[0].get("agent").and_then(Value::as_str),
            Some("counter")
        );
        assert!(reports[0].get("report").is_some(), "the answer itself");
    }

    /// A child that ran sixty tool calls produces a step list larger than the
    /// context it is read into: it spills to an artifact, and the caller then
    /// spends turns paging the artifact back in to answer a question its report
    /// already answered.
    #[tokio::test]
    async fn a_transcript_is_bounded_even_when_nobody_asks() {
        let (registry, outbox, _owner) = registry_with_outbox();
        *outbox.steps.lock().unwrap() = (0..500).map(|n| format!("step {n}")).collect();
        let spawned = call(
            &registry,
            "agent.spawn",
            json!({ "objective": "read everything", "name": "reader" }),
        )
        .await;
        let session = spawned
            .get("session")
            .and_then(Value::as_str)
            .expect("session id")
            .to_string();

        let shown = call(
            &registry,
            "agent",
            json!({ "action": "transcript", "agent": session }),
        )
        .await;
        assert_eq!(shown.get("total").and_then(Value::as_u64), Some(500));
        assert_eq!(
            shown.get("showing").and_then(Value::as_u64),
            Some(40),
            "an unbounded default is what spilled the transcript to an artifact"
        );
        // The tail, not the head: it is where the answer was forming.
        let steps = shown.get("steps").and_then(Value::as_array).unwrap();
        assert_eq!(
            steps.last().and_then(Value::as_str),
            Some("step 499"),
            "the most recent step must survive the bound"
        );
    }

    /// Returns the registry and what the child was handed, filled once it runs.
    fn registry_with_agents() -> (Arc<ToolRegistry>, Arc<Mutex<Vec<String>>>) {
        let saw = Arc::new(Mutex::new(Vec::new()));
        let mut registry = ToolRegistry::default();
        let control = Arc::new(
            orchestrator::AgentControl::new(
                Arc::new(EchoRunner { saw: saw.clone() }),
                tokio_util::sync::CancellationToken::new(),
            )
            .with_outbox(Arc::new(TestOutbox::default())),
        );
        registry.register_agents(control, 8);
        let parent = registry.agent_parent_handle();
        // A spawn is addressed to the owning session, so one has to exist.
        *registry.agent_session_handle().lock().unwrap() = Some(ulid::Ulid::new());
        let registry = Arc::new(registry);
        // What `main` does once the kernel exists: children narrow from the
        // finished registry.
        let parent_executor: Arc<dyn kernel::Executor> = registry.clone();
        *parent.lock().unwrap() = Some(Arc::downgrade(&parent_executor));
        (registry, saw)
    }

    /// The registry owns `agent.spawn`, which holds the slot naming the executor
    /// a child inherits from — which is the registry. Strong, that loop is never
    /// collected, and the registry, every tool in it, the control plane and each
    /// child's worktree lease outlive their session for the life of the process.
    #[tokio::test]
    async fn the_tool_graph_is_collected_when_its_session_ends() {
        let (registry, _saw) = registry_with_agents();
        let watching = Arc::downgrade(&registry);
        assert!(watching.upgrade().is_some(), "alive while held");
        drop(registry);
        assert!(
            watching.upgrade().is_none(),
            "the registry outlived every strong reference to it"
        );
    }

    #[tokio::test]
    async fn agent_spawn_returns_at_once_and_delegates_read_only() {
        let (registry, saw) = registry_with_agents();
        assert!(
            registry
                .specs()
                .iter()
                .any(|spec| spec.name == "agent.spawn"),
            "agent.spawn must reach the model"
        );

        let observation = registry
            .execute(&kernel::ToolIntent {
                id: "i1".into(),
                tool: "agent.spawn".into(),
                args: json!({ "objective": "survey the crate" }),
            })
            .await;
        assert_eq!(observation.status, kernel::ObsStatus::Ok);
        // The call returns immediately — there is no waiting path left, so a
        // report here would mean the turn had been blocked to produce it.
        assert_eq!(observation.payload["status"], "running");
        assert!(observation.payload["agent"].as_str().is_some());

        for _ in 0..20_000 {
            if !saw.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        // The child inherited the parent's registry but only its read-only half.
        let tools = saw.lock().unwrap().clone();
        assert!(!tools.is_empty(), "the child never ran");
        assert!(
            !tools.iter().any(|tool| tool == "edit"),
            "child got a write tool: {tools:?}"
        );
    }

    /// A child is a whole session and routinely outlives any per-tool cap. The
    /// Delegation costs two names in a read-only tree and three where a child
    /// can write. The six verbs that only look at an agent share `agent`;
    /// starting work — a spawn or a follow-up, which are admitted identically —
    /// shares `agent.spawn`; landing a child's patch stays alone, because it is
    /// the one that touches the tree.
    #[test]
    fn delegation_exposes_two_names_plus_apply_where_children_can_write() {
        let (registry, _saw) = registry_with_agents();
        let mut names: Vec<String> = registry
            .tool_names()
            .into_iter()
            .filter(|name| name.starts_with("agent"))
            .collect();
        names.sort();
        assert_eq!(names, ["agent", "agent.spawn"]);
    }

    /// default 60s killed every agent that did real work — and killed it from
    /// the parent's side, so the report was lost even though the child had been
    /// making progress.
    #[test]
    fn delegation_is_not_subject_to_the_per_tool_timeout() {
        let (registry, _saw) = registry_with_agents();
        let spawn = registry
            .tools
            .get("agent.spawn")
            .expect("agent.spawn is registered");
        assert_eq!(
            spawn.timeout(&json!({})),
            None,
            "a sub-agent must be bounded by its turn budget, not a tool timeout"
        );
    }

    #[tokio::test]
    async fn reading_a_directory_says_what_to_use_instead() {
        let dir = test_support::scratch("medha-dirread");
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let tool = FsRead {
            sbx,
            shown: Default::default(),
        };
        // "Is a directory (os error 21)" names the problem and no remedy.
        let error = tool
            .execute(&json!({ "path": "inner" }))
            .await
            .expect_err("a directory is not readable as a file");
        let message = error.to_string();
        assert!(message.contains("`ls`"), "unhelpful: {message}");
        assert!(message.contains("depth"), "unhelpful: {message}");
    }

    #[tokio::test]
    async fn reading_a_missing_file_reports_it_rather_than_returning_empty() {
        let dir = std::env::temp_dir().join(format!("medha-missing-{}", ulid_like()));
        std::fs::create_dir_all(&dir).unwrap();
        let sbx = Arc::new(WorkspaceSandbox::new_jailed(&dir).unwrap());
        let tool = FsRead {
            sbx,
            shown: Default::default(),
        };

        let error = tool
            .execute(&json!({ "path": "nope.txt" }))
            .await
            .expect_err("a missing file must not read as empty");
        assert!(
            error.to_string().contains("read failed"),
            "unclear: {error}"
        );

        // The same for an absolute path outside the workspace with no gate
        // wired: denied, never silently empty.
        let outside = std::env::temp_dir().join(format!("medha-missing-out-{}", ulid_like()));
        assert!(
            tool.execute(&json!({ "path": outside.to_string_lossy() }))
                .await
                .is_err(),
            "an unauthorised path must not read as empty"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn agent_spawn_without_an_objective_is_rejected() {
        let (registry, _saw) = registry_with_agents();
        let observation = registry
            .execute(&kernel::ToolIntent {
                id: "i1".into(),
                tool: "agent.spawn".into(),
                args: json!({ "objective": "  " }),
            })
            .await;
        assert_ne!(observation.status, kernel::ObsStatus::Ok);
    }

    /// Counts how many times the user was asked, so "one file, one dialog" is
    /// checked rather than assumed.
    struct CountingGate(Arc<std::sync::atomic::AtomicUsize>);
    #[async_trait]
    impl kernel::HumanGate for CountingGate {
        async fn confirm(
            &self,
            _action: &str,
            _detail: Option<&str>,
            _escalated: bool,
        ) -> kernel::Approval {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            kernel::Approval::Once
        }
    }

    #[tokio::test]
    async fn reading_one_file_outside_the_workspace_asks_exactly_once() {
        // Resolving is what prompts, and fs.read resolved three times — a
        // directory check, a size guard, then the read — so a single
        // whole-file read raised three approval dialogs for the same path.
        // Only out-of-workspace paths reach the permission system, which is why
        // this stayed invisible while working inside the workspace.
        let ws = std::env::temp_dir().join(format!("medha-ws-{}", ulid_like()));
        let outside = std::env::temp_dir().join(format!("medha-out-{}", ulid_like()));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("app.py");
        std::fs::write(&target, "print('hi')\n").unwrap();

        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sbx = Arc::new(
            WorkspaceSandbox::new(
                &ws,
                outside.join("trust.lock"),
                ws.join("audit.log"),
                Some(Arc::new(CountingGate(asked.clone()))),
            )
            .unwrap(),
        );
        let tool = FsRead {
            sbx,
            shown: Default::default(),
        };

        let out = tool
            .execute(&json!({ "path": target.to_string_lossy() }))
            .await
            .unwrap();
        assert_eq!(out["content"], "print('hi')\n");
        assert_eq!(
            asked.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one file should cost the user exactly one approval"
        );

        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[tokio::test]
    async fn a_preview_never_raises_a_permission_prompt() {
        let ws = std::env::temp_dir().join(format!("medha-pv-ws-{}", ulid_like()));
        let outside = std::env::temp_dir().join(format!("medha-pv-out-{}", ulid_like()));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let existing = outside.join("existing.txt");
        std::fs::write(&existing, "old contents\n").unwrap();

        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sbx = Arc::new(
            WorkspaceSandbox::new(
                &ws,
                outside.join("trust.lock"),
                ws.join("audit.log"),
                Some(Arc::new(CountingGate(asked.clone()))),
            )
            .unwrap(),
        );

        let card = read_or_flag_unreadable(&sbx, &existing.to_string_lossy(), false).await;
        assert_eq!(
            asked.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a preview must not prompt"
        );
        // It cannot read the file, so it must NOT report it as new: calling a
        // destructive overwrite a "new file" hides it from the approval card.
        assert!(card.1, "an unreadable existing file must be flagged");

        // The same call from execute may ask, and asks exactly once.
        let (content, unreadable) =
            read_or_flag_unreadable(&sbx, &existing.to_string_lossy(), true).await;
        assert_eq!(
            asked.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "execute should ask once, not repeatedly"
        );
        assert_eq!(content, "old contents\n");
        assert!(!unreadable);

        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// In-workspace previews are the common case and must keep showing the real
    /// before/after — the no-prompt path must not blind them.
    #[tokio::test]
    async fn an_in_workspace_preview_still_reads_the_file() {
        let ws = std::env::temp_dir().join(format!("medha-pv-in-{}", ulid_like()));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "hello\n").unwrap();
        let trust = std::env::temp_dir().join(format!("medha-pv-trust-{}.lock", ulid_like()));

        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sbx = Arc::new(
            WorkspaceSandbox::new(
                &ws,
                trust,
                ws.join("audit.log"),
                Some(Arc::new(CountingGate(asked.clone()))),
            )
            .unwrap(),
        );

        let (content, unreadable) = read_or_flag_unreadable(&sbx, "a.txt", false).await;
        assert_eq!(
            content, "hello\n",
            "an in-workspace preview must still read"
        );
        assert!(!unreadable);
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);

        // A file that genuinely does not exist is a new file, not an overwrite.
        let (content, unreadable) = read_or_flag_unreadable(&sbx, "brand-new.txt", false).await;
        assert!(content.is_empty());
        assert!(!unreadable, "a new in-workspace file must not warn");

        let _ = std::fs::remove_dir_all(&ws);
    }
}

#[cfg(all(test, unix))]
mod shell_approval_tests;

#[cfg(test)]
#[path = "image_view_tests.rs"]
mod image_view_tests;

#[cfg(test)]
#[path = "mcp_status_tests.rs"]
mod mcp_status_tests;

#[cfg(test)]
#[path = "lane_keys_tests.rs"]
mod lane_keys_tests;

#[cfg(test)]
#[path = "injection_flow_tests.rs"]
mod injection_flow_tests;

#[cfg(test)]
#[path = "project_skill_rebase_tests.rs"]
mod project_skill_rebase_tests;
