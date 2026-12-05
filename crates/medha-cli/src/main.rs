//! Medha CLI entrypoint. Configuration resolves from flags, environment,
//! saved user settings, and finally first-run TUI setup.

mod application_artifacts;
mod application_catalog;
mod application_commands;
mod application_mcp;
mod application_resources;
mod application_session;
mod attachments;
mod autopilot_network;
mod chat;
mod chat_agents;
mod chat_history;
mod chat_presentation;
mod chat_questions;
mod chat_session;
mod chatgpt_signin;
mod connectors;
mod desktop_changes;
mod desktop_controls;
mod desktop_extensions;
mod desktop_intake;
mod desktop_keys;
mod desktop_mcp_registry;
mod desktop_memory;
mod desktop_preferences;
mod desktop_rewind;
mod desktop_screens;
mod desktop_service;
mod desktop_skills;
mod editor;
mod gateway_command;
mod gateway_service;
mod hook_files;
mod lock_edit;
mod mcp_host;
mod messaging_setup;
mod pairing_command;
mod personal_chats;
mod plugins_cmd;
mod self_update;
mod serve;
mod serve_chats;
mod skill_hub;
mod tui_tea;
mod usage_insights;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
#[cfg(test)]
use kernel::Provider;
use kernel::{EventLog, Kernel, Message, Session};
#[cfg(test)]
use runtime::approvals::{approve_list_from, unknown_approvals};
#[cfg(test)]
use runtime::reasoning::normalize_reasoning_on;
pub(crate) use runtime::reasoning::reasoning_on_config;
use runtime::{agents, config, plugin_session};
use sandbox::WorkspaceSandbox;
use std::io::{IsTerminal, Write};
use std::sync::Arc;

/// Apply environment overrides to one task's shared budget pool.
pub(crate) fn task_budget(base: &kernel::Budget, slot: &kernel::BudgetHandle) -> kernel::Budget {
    let budget = base
        .claim_startup()
        .unwrap_or_else(|| base.clone().with_fresh_pool());
    if let Ok(mut published) = slot.lock() {
        *published = Some(budget.clone());
    }
    budget
}

/// Build the same initial transcript for every UI surface.
pub(crate) fn session_transcript(
    system: String,
    resumed: Vec<kernel::Message>,
) -> Vec<kernel::Message> {
    let mut transcript = Vec::with_capacity(resumed.len().saturating_add(1));
    transcript.push(kernel::Message::system(system));
    transcript.extend(resumed);
    transcript
}

/// On failure, the log includes work and admissions missing from the caller's
/// pre-turn copy. Preserve its system instructions and replace the rest.
async fn failed_turn_history<L: kernel::EventLog>(
    log: &L,
    session: &kernel::Session,
    previous: &[kernel::Message],
    error: String,
) -> (String, Option<Vec<kernel::Message>>) {
    match log.checked_events(session.id).await {
        Ok(events) => {
            let mut history: Vec<_> = previous
                .iter()
                .take_while(|m| m.role == kernel::Role::System)
                .cloned()
                .collect();
            history.extend(kernel::project_messages(&events));
            (error, Some(history))
        }
        Err(log_error) => (
            format!("{error}; could not restore session history: {log_error}"),
            None,
        ),
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "medha",
    version,
    about = "MEDHA — a verification-first, open-first agent harness"
)]
struct Cli {
    /// Open the TUI straight into model setup (same form as /model add)
    #[arg(long)]
    setup: bool,

    /// Investigate and propose a plan using read-only tools.
    #[arg(long, conflicts_with = "mode")]
    plan: bool,

    /// Execution mode: plan, careful, normal, or autopilot.
    #[arg(long, value_parser = kernel::AutonomyLevel::parse)]
    mode: Option<kernel::AutonomyLevel>,

    /// Require the configured verification command to pass before completion.
    #[arg(long)]
    require_verify: bool,

    /// Override the model for this run
    #[arg(long)]
    model: Option<String>,

    /// Reasoning level: auto, none, minimal, low, medium, high, xhigh, max,
    /// or ultra. Supported values depend on the model/profile.
    #[arg(long = "effort", alias = "reasoning-effort", value_name = "LEVEL",
        value_parser = kernel::ReasoningConfig::from_effort_text)]
    reasoning_effort: Option<kernel::ReasoningConfig>,

    /// Override the provider base URL for this run
    #[arg(long)]
    base_url: Option<String>,

    /// Use the plain scrolling REPL instead of the full-screen TUI (fallback
    /// for terminals that don't support raw mode / alternate screen well).
    #[arg(long)]
    plain: bool,

    /// Connect an editor over Agent Client Protocol on stdio. Chats run in the
    /// shared Medha backend, alongside Desktop and TUI conversations.
    #[arg(long)]
    acp: bool,

    /// With --acp: no one watches this run, so the model is offered no questions to ask.
    /// Approvals still go to the editor.
    #[arg(long, requires = "acp")]
    unattended: bool,

    /// Disable the OS-native execution sandbox — shell/build commands run
    /// directly on the host (only the scanner + approval gate protect you).
    #[arg(long)]
    no_sandbox: bool,

    /// Resume the most recent session in this workspace.
    #[arg(long = "continue", short = 'c')]
    continue_: bool,

    /// Resume a specific session by id (see --sessions).
    #[arg(long)]
    resume: Option<String>,

    /// List past sessions in this workspace and exit.
    #[arg(long)]
    sessions: bool,

    /// Attach a local PNG, JPEG, WebP, or GIF (repeat for multiple images).
    #[arg(long, value_name = "PATH", conflicts_with_all = ["acp", "setup", "sessions"])]
    attach: Vec<std::path::PathBuf>,

    /// The task / prompt
    #[arg(trailing_var_arg = true)]
    prompt: Vec<String>,
}

/// Run isolated fixture scenarios and score their event logs and filesystems.
#[derive(Parser)]
#[command(
    name = "medha gate",
    about = "Run eval scenarios against the agent (deterministic CI for cognition)"
)]
struct GateCli {
    /// A scenario file, a scenario directory, or a directory of scenarios
    path: std::path::PathBuf,
    /// Repeats per scenario — >1 gives a pass-rate + confidence interval
    /// (overrides `[gate] seeds`)
    #[arg(long)]
    seeds: Option<u32>,
    /// Promote threshold, greater than 0.0 through 1.0 (overrides `[gate] pass_threshold`)
    #[arg(long)]
    threshold: Option<f64>,
    /// Machine-readable JSON output for CI
    #[arg(long)]
    json: bool,
    /// Only load and validate the scenario(s) — no model runs. Cheap CI lint.
    #[arg(long)]
    validate: bool,
    /// Confirm a run above the guarded seed count (potentially substantial API cost).
    #[arg(long)]
    yes: bool,
    /// Keep temporary workspaces only for failed runs/checks.
    #[arg(long, conflicts_with = "keep_runs")]
    keep_failures: bool,
    /// Keep every temporary workspace for debugging.
    #[arg(long, conflicts_with = "keep_failures")]
    keep_runs: bool,
}

/// Run scenarios with an isolated `MEDHA_HOME`; exit 0/1/2 means
/// promote/reject/hold respectively.
async fn run_gate_command(args: Vec<String>) -> Result<()> {
    let gc = GateCli::parse_from(std::iter::once("medha-gate".to_string()).chain(args));

    if gc.validate {
        let paths = gate::discover(&gc.path).map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut ok = true;
        for p in &paths {
            match gate::Scenario::load(p) {
                Ok(s) => println!("✔ {} — {} check(s), fixture ok", s.id, s.checks.len()),
                Err(e) => {
                    println!("✗ {}: {e}", p.display());
                    ok = false;
                }
            }
        }
        std::process::exit(if ok { 0 } else { 1 });
    }

    let workspace = std::env::current_dir()?;
    let workspace = workspace.canonicalize().unwrap_or(workspace);
    let lock = runtime::workspace::load_lock(&workspace, &Stderr)?;
    let seeds = gc.seeds.unwrap_or(lock.gate.seeds);
    let threshold = gc.threshold.unwrap_or(lock.gate.pass_threshold);
    gate::validate_run_inputs(seeds, threshold, gc.yes)
        .map_err(|error| anyhow::anyhow!("{error}"))?;

    let cfg = config::load()?;
    let resolved = config::resolve(cfg.as_ref(), None, None)?
        .filter(|resolved| !resolved.provider.base_url.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "the gate needs a configured model — add one with `medha`, or set \
                 MEDHA_BASE_URL / MEDHA_MODEL / MEDHA_API_KEY"
            )
        })?;

    let mut provider_env = vec![
        (
            "MEDHA_BASE_URL".to_string(),
            resolved.provider.base_url.clone(),
        ),
        ("MEDHA_MODEL".to_string(), resolved.provider.model.clone()),
        ("MEDHA_API_KEY".to_string(), resolved.credential.clone()),
        (
            "MEDHA_PROTOCOL".to_string(),
            resolved.provider.protocol.as_str().to_string(),
        ),
        (
            "MEDHA_AUTH".to_string(),
            resolved.provider.auth.as_str().to_string(),
        ),
        (
            "MEDHA_REASONING_SUPPORT".to_string(),
            resolved.provider.reasoning.as_str().to_string(),
        ),
        (
            "MEDHA_IMAGE_INPUT".to_string(),
            resolved.provider.image_input.as_str().to_string(),
        ),
    ];
    if !resolved.provider.headers.is_empty() {
        provider_env.push((
            "MEDHA_HEADERS_JSON".to_string(),
            serde_json::to_string(&resolved.provider.headers)
                .context("serializing provider headers for gate child")?,
        ));
    }

    let run = gate::RunConfig {
        binary: std::env::current_exe()
            .map_err(|e| anyhow::anyhow!("locating the medha binary: {e}"))?,
        provider_env,
        default_wall_s: 600,
        check_sandbox: lock.sandbox.to_config(),
        preserve: if gc.keep_runs {
            gate::PreserveRuns::Always
        } else if gc.keep_failures {
            gate::PreserveRuns::Failures
        } else {
            gate::PreserveRuns::Never
        },
    };

    let results = gate::run_gate(gate::GateOptions {
        path: gc.path,
        seeds,
        min_seeds: lock.gate.min_seeds,
        threshold,
        confirm_costly: gc.yes,
        run,
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?;

    if gc.json {
        println!("{}", gate::report::json(&results));
    } else {
        print!("{}", gate::report::human(&results, seeds));
    }
    std::process::exit(gate::report::exit_code(&results));
}

/// Inspect configuration offline and optionally apply safe repairs.
/// `medha update [--check]`: install the latest release where this copy was installed.
async fn run_update_command(args: &[String]) -> Result<()> {
    let check_only = match args {
        [] => false,
        [flag] if flag == "--check" => true,
        _ => anyhow::bail!("usage: medha update [--check]"),
    };
    let latest = self_update::latest()
        .await
        .context("could not ask GitHub for the latest release")?;
    if !self_update::newer(&latest, self_update::CURRENT) {
        println!("medha {} is the latest version.", self_update::CURRENT);
        return Ok(());
    }
    println!(
        "medha {} is available (you have {}).",
        self_update::shown(&latest),
        self_update::CURRENT
    );
    if check_only {
        return Ok(());
    }
    let Some(install) = self_update::Install::current() else {
        anyhow::bail!(
            "this copy was not installed by Medha's installer, so it cannot update itself. Update it \
             the way you installed it, or install the latest with: {}",
            if cfg!(windows) {
                "irm https://medha.manojavamlabs.com/install.ps1 | iex"
            } else {
                "curl -fsSL https://medha.manojavamlabs.com/install.sh | sh"
            }
        );
    };
    self_update::install(&latest, &install).await?;
    println!("medha {} is installed.", self_update::shown(&latest));
    Ok(())
}

fn run_pulse_command(args: &[String]) -> Result<()> {
    let fix = args.iter().any(|a| a == "--fix" || a == "fix");
    let cfg = config::load()?;
    let here = std::env::current_dir().ok();
    let report = config::pulse(cfg.as_ref(), None, None, here.as_deref());
    print!("{}", report.render());

    if fix {
        let mut cfg = cfg.unwrap_or_default();
        let applied = config::apply_safe_fixes(&mut cfg);
        if applied.is_empty() {
            println!("\nfix: nothing to repair.");
        } else {
            config::save(&cfg)?;
            println!("\nfix: applied {} repair(s):", applied.len());
            for line in applied {
                println!("  ✔ {line}");
            }
        }
    } else if report.has_fixes() {
        println!("\n(run `medha pulse --fix` to apply the fixable items)");
    }
    Ok(())
}

/// Restore file(s) from a snapshot, headlessly — `/rewind` without the TUI
/// or the conversation fork.
#[derive(Parser)]
#[command(
    name = "medha undo",
    about = "Restore file(s) from a snapshot (no conversation change)"
)]
struct UndoCli {
    /// Undo this event and everything after it, instead of just the last write.
    #[arg(long)]
    event: Option<String>,
    /// List recent write events instead of restoring anything.
    #[arg(long)]
    list: bool,
}

#[derive(Parser)]
#[command(name = "medha memory", about = "Inspect and manage persistent memory")]
struct MemoryCli {
    #[command(subcommand)]
    command: MemoryCommand,
}

#[derive(Subcommand)]
enum MemoryCommand {
    List {
        #[arg(long)]
        scope: Option<String>,
    },
    Show {
        name: String,
        #[arg(long)]
        scope: Option<String>,
    },
    Search {
        query: Vec<String>,
    },
    Edit {
        name: String,
        #[arg(long)]
        scope: Option<String>,
    },
    Forget {
        name: String,
        #[arg(long)]
        scope: Option<String>,
    },
    Pin {
        name: String,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        off: bool,
    },
    Pending,
    Approve {
        id: String,
    },
}

fn memory_scope(raw: Option<&str>) -> Result<memory::Scope> {
    match raw {
        None | Some("project") => Ok(memory::Scope::Project),
        Some("user") => Ok(memory::Scope::User),
        Some(other) => anyhow::bail!("unknown memory scope '{other}' (project|user)"),
    }
}

fn memory_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

async fn append_cli_memory_op(
    log: &store::SqliteLog,
    projection: &memory::MemoryProjection,
    session: &Session,
    op: memory::MemoryOp,
) -> Result<()> {
    log.append(kernel::Event::memory_write(
        session,
        serde_json::to_value(&op)?,
    ))
    .await?;
    projection.apply(&op)?;
    Ok(())
}

fn find_memory(
    projection: &memory::MemoryProjection,
    scope: Option<&str>,
    name: &str,
) -> Result<Option<memory::MemoryEntry>> {
    if let Some(scope) = scope {
        return Ok(projection.get(memory_scope(Some(scope))?, name)?);
    }
    Ok(projection
        .get(memory::Scope::Project, name)?
        .or(projection.get(memory::Scope::User, name)?))
}

async fn run_memory_command(args: Vec<String>) -> Result<()> {
    let cli = MemoryCli::parse_from(std::iter::once("medha-memory".to_string()).chain(args));
    let cwd = std::env::current_dir()?;
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    let state = config::state_dir(&cwd)?;
    let medha_home = config::medha_home()?;
    let log = store::SqliteLog::open_with_mutation_lock(
        state.join("events.db"),
        medha_home.join("mutations.db"),
    )?;
    // Serialize global user-memory projection with the requested mutation.
    let _memory_lease = log.acquire_mutation_lease("memory:*").await?;
    let projection =
        memory::MemoryProjection::open(state.join("memory.db"), medha_home.join("memory.db"))?;
    projection.rebuild_project(log.memory_events()?.into_iter())?;

    match cli.command {
        MemoryCommand::List { scope } => {
            let scope = scope
                .as_deref()
                .map(|value| memory_scope(Some(value)))
                .transpose()?;
            let now = memory_now();
            let entries = projection
                .list()?
                .into_iter()
                .filter(|entry| scope.is_none_or(|scope| entry.scope == scope))
                .collect::<Vec<_>>();
            if entries.is_empty() {
                println!("No memories found.");
            } else {
                for entry in entries {
                    let age = ((now - entry.updated).max(0.0) / 86_400.0).floor() as u64;
                    println!(
                        "{}  [{} · {} · {}d{}]  {}",
                        entry.name,
                        entry.scope.as_str(),
                        entry.trust.as_str(),
                        age,
                        if entry.pinned { " · pinned" } else { "" },
                        entry.description
                    );
                }
            }
        }
        MemoryCommand::Show { name, scope } => {
            let entry = find_memory(&projection, scope.as_deref(), &name)?
                .ok_or_else(|| anyhow::anyhow!("memory '{name}' not found"))?;
            println!("{} [{}]", entry.name, entry.scope.as_str());
            println!("kind: {}", entry.kind.as_str());
            println!("trust: {}", entry.trust.as_str());
            println!("confidence: {}", entry.confidence.as_str());
            println!("version: {}", entry.version);
            println!("pinned: {}", entry.pinned);
            println!("description: {}", entry.description);
            println!("claim:\n{}", entry.claim);
            println!("provenance:");
            let all_events = log.all_events()?;
            for event_id in &entry.provenance {
                if let Some(event) = all_events.iter().find(|event| event.id == *event_id) {
                    println!(
                        "  {}  session={}  kind={}",
                        event.id,
                        event.session_id,
                        event.kind.as_str()
                    );
                } else {
                    println!("  {event_id}  (event not found locally)");
                }
            }
        }
        MemoryCommand::Search { query } => {
            let query = query.join(" ");
            if query.trim().is_empty() {
                anyhow::bail!("memory search needs a non-empty query");
            }
            for entry in projection.search(&query, 20)? {
                println!(
                    "{}  [{} · {}]  {}\n  {}",
                    entry.name,
                    entry.scope.as_str(),
                    entry.trust.as_str(),
                    entry.description,
                    entry.claim.replace('\n', " ")
                );
            }
        }
        MemoryCommand::Edit { name, scope } => {
            let mut entry = find_memory(&projection, scope.as_deref(), &name)?
                .ok_or_else(|| anyhow::anyhow!("memory '{name}' not found"))?;
            // Owner-only, uniquely named, and removed on every exit path.
            let draft = tempfile::Builder::new()
                .prefix("medha-memory-edit-")
                .suffix(".md")
                .tempfile()?;
            let path = draft.path().to_path_buf();
            std::fs::write(&path, &entry.claim)?;
            let editor =
                std::env::var("EDITOR").map_err(|_| anyhow::anyhow!("$EDITOR is not set"))?;
            let mut parts = editor.split_whitespace();
            let program = parts
                .next()
                .ok_or_else(|| anyhow::anyhow!("$EDITOR is empty"))?;
            let status = std::process::Command::new(program)
                .args(parts)
                .arg(&path)
                .status()?;
            if !status.success() {
                anyhow::bail!("editor exited with {status}");
            }
            let edited = std::fs::read_to_string(&path)?;
            drop(draft);
            if edited.trim().is_empty() {
                anyhow::bail!("edited memory claim is empty");
            }
            let session = Session::new();
            let evidence = log
                .append(kernel::Event::user_message(
                    &session,
                    &format!("CLI memory edit: {name}"),
                ))
                .await?;
            entry.claim = edited.trim_end().to_string();
            entry.trust = kernel::TrustLabel::User;
            entry.confidence = memory::ConfidenceRung::UserStated;
            entry.provenance.push(evidence.id);
            entry.sessions.push(session.id);
            entry.version += 1;
            entry.updated = memory_now();
            append_cli_memory_op(
                &log,
                &projection,
                &session,
                memory::MemoryOp::Update { entry },
            )
            .await?;
            println!("Updated '{name}' through the event log.");
        }
        MemoryCommand::Forget { name, scope } => {
            let scope = memory_scope(scope.as_deref())?;
            if projection.get(scope, &name)?.is_none() {
                anyhow::bail!("memory '{name}' not found in {} scope", scope.as_str());
            }
            append_cli_memory_op(
                &log,
                &projection,
                &Session::new(),
                memory::MemoryOp::Forget {
                    scope,
                    name: name.clone(),
                },
            )
            .await?;
            println!("Forgot '{name}'.");
        }
        MemoryCommand::Pin { name, scope, off } => {
            let scope = memory_scope(scope.as_deref())?;
            if projection.get(scope, &name)?.is_none() {
                anyhow::bail!("memory '{name}' not found in {} scope", scope.as_str());
            }
            append_cli_memory_op(
                &log,
                &projection,
                &Session::new(),
                memory::MemoryOp::Pin {
                    scope,
                    name: name.clone(),
                    pinned: !off,
                },
            )
            .await?;
            println!("{} '{name}'.", if off { "Unpinned" } else { "Pinned" });
        }
        MemoryCommand::Pending => {
            let dir = state.join("memory-pending");
            let mut paths = std::fs::read_dir(&dir)
                .map(|entries| {
                    entries
                        .filter_map(Result::ok)
                        .map(|entry| entry.path())
                        .collect()
                })
                .unwrap_or_else(|_| Vec::<std::path::PathBuf>::new());
            paths.sort();
            if paths.is_empty() {
                println!("No pending memory writes.");
            }
            for path in paths {
                if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
                    println!("{}", path.file_stem().unwrap_or_default().to_string_lossy());
                }
            }
        }
        MemoryCommand::Approve { id } => {
            let pending_id = ulid::Ulid::from_string(&id)
                .map_err(|_| anyhow::anyhow!("pending id must be a ULID"))?;
            let path = state
                .join("memory-pending")
                .join(format!("{pending_id}.json"));
            let op: memory::MemoryOp = serde_json::from_slice(&std::fs::read(&path)?)?;
            append_cli_memory_op(&log, &projection, &Session::new(), op).await?;
            std::fs::remove_file(path)?;
            println!("Approved pending memory {pending_id}.");
        }
    }
    Ok(())
}

struct WriteEvent {
    id: ulid::Ulid,
    session: ulid::Ulid,
    path: String,
    ts: f64,
}

/// Write-family observations (same `snapshot`-key check as `rollback_plan`),
/// newest first across all sessions.
async fn recent_writes(log: &store::SqliteLog, limit: usize) -> Vec<WriteEvent> {
    if limit == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for meta in log.list_sessions().unwrap_or_default() {
        let events = kernel::EventLog::events(log, meta.id).await;
        for e in events.iter().rev() {
            if e.kind != kernel::EventKind::ToolObs {
                continue;
            }
            let Some(result) = e.payload.get("payload").and_then(|p| p.as_object()) else {
                continue;
            };
            if let Some(id) = result.get("checkpoint").and_then(serde_json::Value::as_str) {
                out.push(WriteEvent {
                    id: e.id,
                    session: meta.id,
                    path: format!("command checkpoint {id}"),
                    ts: e.ts,
                });
                continue;
            }
            if !result.contains_key("snapshot") {
                continue;
            }
            let Some(path) = result.get("path").and_then(|p| p.as_str()) else {
                continue;
            };
            out.push(WriteEvent {
                id: e.id,
                session: meta.id,
                path: path.to_string(),
                ts: e.ts,
            });
        }
    }
    // Storage order can differ from timestamps, so truncate only after merging.
    out.sort_by(|a, b| b.ts.total_cmp(&a.ts).then_with(|| b.id.cmp(&a.id)));
    out.truncate(limit);
    out
}

async fn run_undo_command(args: Vec<String>) -> Result<()> {
    let uc = UndoCli::parse_from(std::iter::once("medha-undo".to_string()).chain(args));

    let cwd = std::env::current_dir()?;
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    let state = config::state_dir(&cwd)?;
    let medha_home = config::medha_home()?;
    let log = store::SqliteLog::open_with_mutation_lock(
        state.join("events.db"),
        medha_home.join("mutations.db"),
    )?;

    if uc.list {
        let writes = recent_writes(&log, 10).await;
        if writes.is_empty() {
            println!("No file writes recorded in this workspace yet.");
            return Ok(());
        }
        println!("Recent writes in this workspace (newest first):\n");
        for w in &writes {
            let when = chrono::DateTime::from_timestamp(w.ts as i64, 0)
                .map(|d| {
                    d.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            println!("  {}  {when}  {}", w.id, w.path);
        }
        println!("\nUndo one:  medha undo --event <id>");
        return Ok(());
    }

    // Hold the mutation lease from planning through restore.
    let _undo_lease = log.acquire_mutation_lease("state:*").await?;

    let (session_id, target) = if let Some(idstr) = &uc.event {
        let target = ulid::Ulid::from_string(idstr.trim())
            .map_err(|_| anyhow::anyhow!("invalid event id '{idstr}'"))?;
        let mut found = None;
        for meta in log.list_sessions().unwrap_or_default() {
            let events = kernel::EventLog::events(&log, meta.id).await;
            if events.iter().any(|e| e.id == target) {
                found = Some(meta.id);
                break;
            }
        }
        let session_id = found
            .ok_or_else(|| anyhow::anyhow!("event {target} not found in this workspace's log"))?;
        (session_id, target)
    } else {
        let writes = recent_writes(&log, 1).await;
        let Some(last) = writes.into_iter().next() else {
            println!("Nothing to undo — no file writes recorded in this workspace yet.");
            return Ok(());
        };
        (last.session, last.id)
    };

    let events = kernel::EventLog::events(&log, session_id).await;
    let plan = kernel::events::rollback_plan_in(&events, target, &cwd);
    if plan.is_empty() {
        println!(
            "Nothing to undo at event {target} (not a write, or already at the workspace's HEAD state)."
        );
        return Ok(());
    }

    let trust_path = state.join("trust.lock");
    let audit_path = state.join("logs").join("audit.log");
    let sandbox = WorkspaceSandbox::new_with_state_root(
        cwd.clone(),
        trust_path,
        audit_path,
        Some(Arc::new(kernel::AutoDeny)),
        sandbox::ApprovedRoots::default(),
        medha_home.clone(),
    )?
    .with_snapshots_dir(state.join("snapshots"))
    .with_command_snapshots_dir(config::command_snapshots_dir(&cwd)?);

    println!(
        "Restoring {} file(s) to their state at event {target}:",
        plan.len()
    );
    for f in &plan {
        match &f.snapshot {
            Some(_) => println!("  {} — reverted to the snapshot before that write", f.path),
            None => println!(
                "  {} — removed (it was created at/after this point)",
                f.path
            ),
        }
    }
    let report = sandbox.restore_plan(&plan).await?;
    for path in &report.expired {
        println!("  {path}: not restored, its backup has expired");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    // Never let repository `.env` files override Medha's provider or secrets.
    // Child processes still receive their normally inherited environment.

    // Parse subcommands before the trailing free-form prompt consumes them.
    let raw: Vec<String> = std::env::args().collect();
    if raw.get(1).map(|s| s == "gate").unwrap_or(false) {
        return run_gate_command(raw[2..].to_vec()).await;
    }
    if raw.get(1).map(|s| s == "undo").unwrap_or(false) {
        return run_undo_command(raw[2..].to_vec()).await;
    }
    if raw.get(1).map(|s| s == "memory").unwrap_or(false) {
        return run_memory_command(raw[2..].to_vec()).await;
    }
    if raw.get(1).map(|s| s == "pulse").unwrap_or(false) {
        return run_pulse_command(&raw[2..]);
    }
    if raw.get(1).map(|s| s == "plugins").unwrap_or(false) {
        return plugins_cmd::run(raw[2..].to_vec());
    }
    if raw.get(1).map(|s| s == "mcp").unwrap_or(false) {
        return run_mcp_command(raw[2..].to_vec()).await;
    }
    if raw.get(1).map(|s| s == "lsp").unwrap_or(false) {
        return run_lsp_command(&raw[2..]).await;
    }
    if raw.get(1).map(|s| s == "trust").unwrap_or(false) {
        return run_trust_command(&raw[2..]).await;
    }
    if raw.get(1).map(|s| s == "serve").unwrap_or(false) {
        return serve::run(&raw[2..]).await;
    }
    if raw.get(1).map(|s| s == "update").unwrap_or(false) {
        return run_update_command(&raw[2..]).await;
    }
    if raw.get(1).map(|s| s == "gateway").unwrap_or(false) {
        return gateway_command::run(&raw[2..]).await;
    }
    if raw.get(1).map(|s| s == "pairing").unwrap_or(false) {
        return pairing_command::run(&raw[2..]);
    }

    let cli = Cli::parse();

    if cli.setup && !std::io::stdin().is_terminal() {
        anyhow::bail!("--setup opens the interactive TUI and needs a terminal");
    }

    // Session listing must not resolve credentials.
    if cli.sessions {
        let cwd = std::env::current_dir()?;
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        let state = config::state_dir(&cwd)?;
        warn_legacy_state(&cwd, &state);
        print_sessions(&store::SqliteLog::open(state.join("events.db"))?)?;
        return Ok(());
    }

    // A flag wins over the environment. An invalid setting there, for anything no flag
    // chose, must fail before provider discovery or startup effects.
    let flagged_mode = if cli.plan {
        Some(kernel::AutonomyLevel::Plan)
    } else {
        cli.mode
    };
    let process =
        runtime::SessionOptions::from_process(flagged_mode, cli.reasoning_effort.clone())?;
    let lock_cwd = std::env::current_dir()?;
    let options = runtime::SessionOptions {
        model: cli.model.clone(),
        base_url: cli.base_url.clone(),
        require_verify: cli.require_verify,
        sandbox: if cli.no_sandbox {
            Some(sandbox::BackendKind::Host)
        } else {
            process.sandbox
        },
        resume: match (&cli.resume, cli.continue_) {
            (Some(id), _) => runtime::Resume::Id(id.clone()),
            (None, true) => runtime::Resume::Latest,
            (None, false) => runtime::Resume::None,
        },
        prompt: if cli.prompt.is_empty() && !cli.attach.is_empty() {
            "Describe the attached image(s).".to_string()
        } else {
            cli.prompt.join(" ")
        },
        attach: cli.attach.clone(),
        mcp_host: runtime::mcp_shared::endpoint(),
        first_run_setup: cli.setup,
        unattended: cli.unattended,
        may_start_unconfigured: cli.setup
            || (!cli.acp
                && !cli.plain
                && cli.attach.is_empty()
                && cli.prompt.join(" ").trim().is_empty()
                && std::io::stdin().is_terminal()),
        ..process
    };
    let interactive = !cli.acp
        && !cli.plain
        && std::io::stdin().is_terminal()
        && (cli.setup || (options.prompt.trim().is_empty() && cli.attach.is_empty()));
    if interactive {
        return tui_tea::backend_ui::run(lock_cwd, options.startup(), cli.setup).await;
    }
    if cli.acp {
        return editor::run(options.startup(), tokio::io::stdin(), tokio::io::stdout()).await;
    }
    let lock = runtime::workspace::load_lock(&lock_cwd, &Stderr)?;
    let runtime::session::Choices {
        autonomy,
        verify_command: verify_cmd,
        verify_required,
        verify_timeout,
    } = runtime::session::Choices::of(&lock, &options, &lock_cwd)?;

    let model = runtime::model::resolve(&lock, &options, &Stderr).await?;

    let workspace_home = runtime::Workspace::open(lock_cwd, &Stderr)?;

    // Never write logs over the TUI.
    let logs_dir = workspace_home.state.join("logs");
    std::fs::create_dir_all(&logs_dir).ok();
    let (log_writer, _log_guard) =
        tracing_appender::non_blocking(tracing_appender::rolling::never(&logs_dir, "medha.log"));
    tracing_subscriber::fmt()
        .with_writer(log_writer)
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let has_task = !options.prompt.trim().is_empty();
    let is_tty = std::io::stdin().is_terminal();
    let pick_surface = |_: &std::path::Path, _: &str| runtime::Surface {
        gate: if is_tty {
            Arc::new(TerminalGate)
        } else {
            Arc::new(kernel::AutoDeny)
        },
        asker: Arc::new(kernel::NoAsker),
        agents: None,
    };
    let runtime::session::Started {
        kernel,
        session,
        system,
        resumed,
        prompt,
        attached_images,
        log: _,
        model_name,
        model_profiles: _,
        active_profile: _,
        max_ctx,
        open_setup: _,
        base_budget,
        agent_budget,
        agent_control,
        ui_config: _,
        workspace: _,
        skill_store: _,
        memory_store: _,
        k3_budget_tokens: _,
        stale_after_days: _,
        known_tools: _,
        all_tools: _,
        search_handle: _,
        lsp_manager,
        mcp_manager,
        session_plugins: _,
        configured_mcp: _,
        session_mcp_ids: _,
        plugin_mcp_ids: _,
        scratch: _scratch,
    } = runtime::session::start(
        runtime::session::Start {
            lock: &lock,
            options: &options,
            workspace: &workspace_home,
            model,
            autonomy,
            verify_command: verify_cmd,
            verify_required,
            verify_timeout,
            notices: &Stderr,
        },
        pick_surface,
    )
    .await?;

    let mode = if has_task { "headless" } else { "repl" };
    tracing::info!(model = %model_name, mode, "medha session start");

    if !has_task {
        let surface_result = if is_tty {
            run_repl(
                &kernel,
                &session,
                system,
                &model_name,
                max_ctx,
                base_budget.clone(),
                Arc::clone(&agent_budget),
                resumed,
            )
            .await
        } else {
            eprintln!("usage: medha \"<task>\"   (run `medha --setup` to reconfigure)");
            Ok(())
        };
        // Shutdown persists partial child results before releasing the surface.
        if let Some(control) = &agent_control {
            control.shutdown().await;
        }
        if let Some(manager) = &lsp_manager {
            manager.shutdown_all().await;
        }
        if let Some(manager) = &mcp_manager {
            manager.shutdown().await;
        }
        surface_result?;
        return Ok(());
    }

    let mut messages = session_transcript(system, resumed);
    let mut taken: Vec<orchestrator::AgentResult> = Vec::new();
    if let Some(control) = &agent_control {
        taken =
            agents::collect_reports(control, session.id, &kernel.artifacts, &mut messages).await;
    }

    let mut input = Message::user(prompt);
    input.attachments = attached_images;
    messages.push(input);
    let sink = PrintSink::plain();
    let run = kernel
        .run_session(
            &session,
            messages,
            task_budget(&base_budget, &agent_budget),
            &sink,
            None,
        )
        .await;
    sink.settle();
    let committed = run.is_ok();
    let outcome = match run {
        Ok((_t, kernel::StopReason::Budget(stop))) => Err(anyhow::anyhow!(
            "headless run stopped because the {} limit was reached; raise the limit to continue",
            stop.label()
        )),
        Ok((_t, kernel::StopReason::Interrupted)) => {
            Err(anyhow::anyhow!("headless run was interrupted"))
        }
        Ok((_t, kernel::StopReason::VerificationFailed)) => Err(anyhow::anyhow!(
            "completion blocked: required verification failed; review the check output and continue to fix it"
        )),
        Ok((_t, kernel::StopReason::Finished)) => {
            println!();
            sink.report_cache();
            Ok(())
        }
        Ok((_t, kernel::StopReason::Blocked)) => {
            Err(anyhow::anyhow!("the prompt was blocked by a plugin hook"))
        }
        Ok((_t, kernel::StopReason::RefusedRepeatedly)) => Err(anyhow::anyhow!(
            "headless run stopped: its actions were refused again and again; it needs approvals no one could give"
        )),
        Err(error) => Err(anyhow::anyhow!("headless run failed: {error}")),
    };
    if let Some(control) = &agent_control {
        // Acknowledge only after the consuming turn is durable.
        if committed {
            control.settle(session.id, &taken).await;
        }
        control.shutdown().await;
    }
    kernel
        .observe_hook(
            &session,
            kernel::HookPoint::SessionEnd,
            serde_json::json!({ "source": "headless" }),
        )
        .await;
    if let Some(manager) = &lsp_manager {
        manager.shutdown_all().await;
    }
    if let Some(manager) = &mcp_manager {
        manager.shutdown().await;
    }
    outcome
}

/// Manage MCP server definitions and credentials.
async fn run_mcp_command(args: Vec<String>) -> Result<()> {
    let mut cfg = config::load()?.unwrap_or_default();
    match args.first().map(String::as_str).unwrap_or("list") {
        "list" => {
            if cfg.mcp.is_empty() {
                println!("no MCP servers configured (~/.medha/config.toml)");
            } else {
                let off = cfg.mcp.values().filter(|s| s.disabled).count();
                println!(
                    "MCP servers ({}{}):",
                    cfg.mcp.len(),
                    match off {
                        0 => String::new(),
                        n => format!(", {n} disabled"),
                    }
                );
                for (id, server) in &cfg.mcp {
                    let trust = if server.trust.is_empty() {
                        "workspace"
                    } else {
                        &server.trust
                    };
                    let key = if config::mcp_key_present(id, server) {
                        "  · key stored"
                    } else {
                        ""
                    };
                    let filter = match (&server.allow_tools[..], &server.deny_tools[..]) {
                        ([], []) => String::new(),
                        (allow, deny) => format!(
                            "\n      tools: {}{}",
                            if allow.is_empty() {
                                "all".to_string()
                            } else {
                                allow.join(", ")
                            },
                            if deny.is_empty() {
                                String::new()
                            } else {
                                format!(" minus {}", deny.join(", "))
                            }
                        ),
                    };
                    let scheme = match server.auth.as_str() {
                        "" if server.url.is_empty() => "stdio",
                        "" => "http",
                        other => other,
                    };
                    let state = if server.disabled { "○" } else { "●" };
                    println!(
                        "  {state} {id}  [{trust}/{scheme}]  {}{key}{filter}",
                        server.target()
                    );
                }
            }
        }
        "remove" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: medha mcp remove <id>"))?;
            if let Some(removed) = cfg.mcp.remove(id) {
                config::save(&cfg)?;
                config::delete_mcp_key(id, &removed);
                println!("removed MCP server '{id}' (config + stored key)");
            } else {
                println!("no MCP server '{id}'");
            }
        }
        "add" => {
            let parsed = config::parse_mcp_add_args(args[1..].iter().cloned())?;
            let (id, definition, key) = (parsed.id, parsed.server, parsed.key);
            if let Some(k) = &key {
                config::store_mcp_key(&id, &definition, k)?;
            }
            cfg.mcp.insert(id.clone(), definition);
            config::save(&cfg)?;
            println!(
                "added MCP server '{id}'{}",
                if key.is_some() {
                    " (key stored in the credential store)"
                } else {
                    ""
                }
            );
            print!("connecting… ");
            let _ = std::io::Write::flush(&mut std::io::stdout());
            let manager = one_shot_mcp(&id, &cfg)?;
            manager.connect_startup().await;
            if manager.needs_sign_in(&id).await {
                println!();
                authorize_mcp(&manager, &id).await;
            }
            for status in manager.status().await {
                match status.state {
                    mcp::ServerState::Ready => println!(
                        "ready — {} tool(s){}",
                        status.tools,
                        match status.hidden {
                            0 => String::new(),
                            n => format!(", {n} filtered out"),
                        }
                    ),
                    state => println!(
                        "{state}{}",
                        status.detail.map(|d| format!(" ({d})")).unwrap_or_default()
                    ),
                }
            }
            manager.shutdown().await;
        }
        "auth" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: medha mcp auth <id>"))?;
            if !cfg.mcp.contains_key(id) {
                return Err(anyhow::anyhow!("no MCP server '{id}'"));
            }
            let manager = one_shot_mcp(id, &cfg)?;
            manager.sign_out(id, &cfg.mcp[id].url);
            authorize_mcp(&manager, id).await;
            for status in manager.status().await {
                println!(
                    "{} — {}{}",
                    status.server,
                    status.state,
                    status.detail.map(|d| format!(" ({d})")).unwrap_or_default()
                );
            }
            manager.shutdown().await;
        }
        subcommand @ ("enable" | "disable") => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: medha mcp {subcommand} <id>"))?;
            let server = cfg
                .mcp
                .get_mut(id)
                .ok_or_else(|| anyhow::anyhow!("no MCP server '{id}'"))?;
            server.disabled = subcommand == "disable";
            config::save(&cfg)?;
            println!(
                "MCP server '{id}' {}",
                if subcommand == "disable" {
                    "disabled — its tools no longer reach the model"
                } else {
                    "enabled"
                }
            );
        }
        "tools" => {
            let id = args.get(1).ok_or_else(|| {
                anyhow::anyhow!("usage: medha mcp tools <id> [--on <tool>] [--off <tool>]")
            })?;
            let mut on: Vec<String> = Vec::new();
            let mut off: Vec<String> = Vec::new();
            let mut it = args[2..].iter();
            while let Some(arg) = it.next() {
                match arg.as_str() {
                    "--on" => on.extend(it.next().cloned()),
                    "--off" => off.extend(it.next().cloned()),
                    other => return Err(anyhow::anyhow!("unknown flag '{other}'")),
                }
            }
            if !on.is_empty() || !off.is_empty() {
                let server = cfg
                    .mcp
                    .get_mut(id)
                    .ok_or_else(|| anyhow::anyhow!("no MCP server '{id}'"))?;
                server.deny_tools.retain(|tool| !on.contains(tool));
                for tool in off {
                    if !server.deny_tools.contains(&tool) {
                        server.deny_tools.push(tool);
                    }
                }
                config::save(&cfg)?;
            }
            let manager = one_shot_mcp(id, &cfg)?;
            manager.connect_startup().await;
            let tools = manager.server_tools(id);
            if tools.is_empty() {
                println!("no tools listed for '{id}' (is it connected?)");
            } else {
                let exposed = tools.iter().filter(|(_, on)| *on).count();
                println!("{id} — {exposed}/{} tool(s) exposed:", tools.len());
                for (name, on) in tools {
                    println!("  {} {name}", if on { "●" } else { "○" });
                }
                println!("  · medha mcp tools {id} --off <tool> to hide one");
            }
            manager.shutdown().await;
        }
        other => {
            return Err(anyhow::anyhow!(
                "unknown mcp subcommand '{other}' (use add|list|remove|auth|enable|disable|tools)"
            ));
        }
    }
    Ok(())
}

/// Installation guidance for servers without a safe one-command recipe.
fn lsp_install_hint(id: &str) -> &'static str {
    match id {
        "clangd" => "install LLVM (brew install llvm, apt install clangd)",
        "ruby-lsp" => "gem install ruby-lsp",
        "jdtls" => "install Eclipse JDT language server (brew install jdtls)",
        "omnisharp" => "install the .NET SDK, then OmniSharp",
        "lua-language-server" => "brew install lua-language-server, or a GitHub release",
        "zls" => "build zls from source, or a GitHub release matching your zig",
        "sourcekit-lsp" => "ships with Swift/Xcode toolchains",
        _ => "install this server through its own toolchain",
    }
}

/// List, inspect, or install language servers.
async fn run_lsp_command(args: &[String]) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let lock = lockfile::MedhaLock::load(cwd.join("medha.lock"))?.unwrap_or_default();
    let mut config = lsp::Config {
        enabled: lock.lsp.enabled,
        ..lsp::Config::default()
    };
    for configured in &lock.lsp.servers {
        // Same acceptance the session path applies: a repo cannot self-escalate.
        if configured.command.is_empty()
            || configured.languages.is_empty()
            || configured.trust != "workspace"
        {
            continue;
        }
        config
            .servers
            .retain(|built_in| built_in.id != configured.id);
        config.servers.push(lsp::ServerAdapter {
            id: configured.id.clone(),
            command: configured.command.clone(),
            languages: lsp::language_mappings(&configured.languages),
            root_markers: configured.root_markers.clone(),
            requires_approval: true,
            settings: serde_json::Value::Null,
        });
    }

    match args.first().map(String::as_str).unwrap_or("status") {
        "list" | "status" => {
            if !config.enabled {
                println!("LSP is disabled ([lsp] enabled = false in medha.lock)");
                return Ok(());
            }
            let mut ready = 0usize;
            println!("language servers ({}):", config.servers.len());
            for adapter in &config.servers {
                let program = adapter.command.first().cloned().unwrap_or_default();
                let installed = lsp::server_on_path(&program);
                ready += usize::from(installed);
                let extensions: Vec<&str> = adapter
                    .languages
                    .iter()
                    .map(|language| language.extension.as_str())
                    .collect();
                println!(
                    "  {} {:<24} {:<28} {}",
                    if installed { "●" } else { "○" },
                    adapter.id,
                    format!(".{}", extensions.join(" .")),
                    if installed {
                        program
                    } else {
                        "not installed".into()
                    }
                );
            }
            println!(
                "\n{ready}/{} available here. Servers start on demand, per project root; \
                 a file whose server is missing falls back to text search.",
                config.servers.len()
            );
            let installable: Vec<&str> = config
                .servers
                .iter()
                .filter(|adapter| {
                    !lsp::server_on_path(adapter.command.first().map(String::as_str).unwrap_or(""))
                        && lsp::install_recipe(&adapter.id).is_some()
                })
                .map(|adapter| adapter.id.as_str())
                .collect();
            if !installable.is_empty() {
                println!("  · medha lsp install <id>   ({})", installable.join(", "));
            }
        }
        "install" => {
            let id = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: medha lsp install <server-id>"))?;
            let adapter = config
                .servers
                .iter()
                .find(|adapter| &adapter.id == id)
                .ok_or_else(|| {
                    anyhow::anyhow!("no language server '{id}' (see `medha lsp list`)")
                })?;
            let program = adapter.command.first().cloned().unwrap_or_default();
            if lsp::server_on_path(&program) {
                println!("{id} is already installed ({program})");
                return Ok(());
            }
            let Some((runner, arguments)) = lsp::install_command(id) else {
                return Err(anyhow::anyhow!(
                    "{id} has no one-command install — {}",
                    lsp_install_hint(id)
                ));
            };
            println!("$ {runner} {}", arguments.join(" "));
            if let Some(into) = lsp::server_install_dir() {
                println!("  installing into {}", into.display());
            }
            println!(
                "{}",
                lsp::install_server(
                    id,
                    std::time::Duration::from_millis(lock.lsp.install_timeout_ms)
                )
                .await?
            );
            if !lsp::server_on_path(&program) {
                println!("note: '{program}' is still not resolvable; check the output above");
            }
        }
        other => {
            return Err(anyhow::anyhow!(
                "unknown lsp subcommand '{other}' (use list|status|install)"
            ));
        }
    }
    Ok(())
}

/// Build a short-lived MCP manager for CLI connectivity checks.
fn one_shot_mcp(id: &str, cfg: &config::Config) -> Result<mcp::McpManager> {
    let server = cfg
        .mcp
        .get(id)
        .ok_or_else(|| anyhow::anyhow!("no MCP server '{id}'"))?;
    Ok(mcp::McpManager::new(
        std::env::current_dir()?,
        mcp::Config {
            enabled: true,
            servers: vec![config::resolve_mcp_server(id, server)],
            startup_timeout: std::time::Duration::from_secs(15),
            request_timeout: std::time::Duration::from_secs(10),
            max_reconnects: 1,
            tokens: Some(Arc::new(config::McpTokens)),
            ..mcp::Config::default()
        },
    ))
}

/// Run OAuth while also printing the URL for restricted terminals.
async fn authorize_mcp(manager: &mcp::McpManager, id: &str) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let printer = tokio::spawn(async move {
        while let Some(url) = rx.recv().await {
            println!("open this URL to authorize:\n  {url}");
        }
    });
    if let Err(error) = manager.authorize(id, &tx).await {
        println!("authorization failed: {error}");
    }
    drop(tx);
    let _ = printer.await;
}

/// One action accepts checkout trust and the exact settings shown.
async fn run_trust_command(args: &[String]) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let backend = medha_client::Backend::shared(|| {
        std::env::current_exe().map_err(|error| error.to_string())
    });
    let connection = backend.connection().map_err(anyhow::Error::msg)?;
    if args.iter().any(|arg| arg == "--revoke") {
        connection
            .call_async(
                protocol::Scope::Folder(&cwd),
                &protocol::ChangeResource::RevokeProjectTrust,
            )
            .await
            .map_err(anyhow::Error::msg)?;
        println!(
            "Revoked checkout trust and accepted settings; local language servers stopped. Other processes stop theirs at next use."
        );
        return Ok(());
    }
    let protocol::ResourceResult::ProjectTrust(Some(review)) = connection
        .call_async(
            protocol::Scope::Folder(&cwd),
            &protocol::ReadResource::ProjectTrust,
        )
        .await
        .map_err(anyhow::Error::msg)?
    else {
        anyhow::bail!("The home folder is not a project.")
    };
    println!("Trust checkout: {}", serde_json::to_string(&review.root)?);
    for setting in &review.settings {
        println!(
            "  {} = {} ({})",
            setting.key,
            serde_json::to_string(&setting.value)?,
            setting.effect
        );
    }
    if !args.iter().any(|arg| arg == "--yes") {
        println!("\nRun medha trust --yes to trust this checkout and accept these exact settings.");
        return Ok(());
    }
    connection
        .call_async(
            protocol::Scope::Folder(&cwd),
            &protocol::ChangeResource::TrustProject {
                root: review.root,
                folder: review.folder,
                fingerprint: review.fingerprint,
            },
        )
        .await
        .map_err(anyhow::Error::msg)?;
    println!("Checkout trusted; changed risky values remain disabled until accepted.");
    Ok(())
}

/// Ignore privilege a repository asked for until it is accepted for this
/// workspace. `medha.lock` ships inside a checkout, so it is untrusted input.
/// The terminal's notices go to stderr as they happen.
struct Stderr;

impl runtime::Notices for Stderr {
    fn say(&self, line: &str) {
        eprintln!("{line}");
    }
}

/// Terminal approval prompt.
struct TerminalGate;

#[async_trait::async_trait]
impl kernel::HumanGate for TerminalGate {
    async fn confirm(
        &self,
        action: &str,
        detail: Option<&str>,
        escalated: bool,
    ) -> kernel::Approval {
        println!("\n\x1b[33m⚠ approve {action}?\x1b[0m");
        if escalated {
            println!(
                "\x1b[31m  ⚠ web-tainted action — reviewed every time; 'always' is not offered\x1b[0m"
            );
        }
        if let Some(d) = detail {
            for line in d.lines() {
                if line.starts_with('+') && !line.starts_with("+++") {
                    println!("\x1b[32m{line}\x1b[0m");
                } else if line.starts_with('-') && !line.starts_with("---") {
                    println!("\x1b[31m{line}\x1b[0m");
                } else {
                    println!("{line}");
                }
            }
        }
        if escalated {
            print!("  [1] once  [3] no (default): ");
        } else {
            print!("  [1] once  [2] always  [3] no (default): ");
        }
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        match line.trim().to_lowercase().as_str() {
            "1" | "y" | "yes" | "once" => kernel::Approval::Once,
            "2" | "a" | "always" if !escalated => kernel::Approval::Always,
            _ => kernel::Approval::Deny,
        }
    }
}

/// Compact streaming output for the plain and headless surfaces.
struct PrintSink {
    /// Compiler budget for the REPL pressure meter.
    usage: Option<Arc<std::sync::Mutex<Option<kernel::ContextPressure>>>>,
    /// Prompt tokens this run and how many the provider served from cache.
    /// Accumulated rather than printed on arrival: usage lands mid-stream, and
    /// writing it there cuts the model's own sentence in half.
    cache: std::sync::Mutex<(u64, u64)>,
    /// The reply being streamed, held when stdout is not a terminal, so a restart drops it instead of a
    /// script reading it twice. A terminal shows it live and marks a restart.
    pending: Option<std::sync::Mutex<String>>,
}

impl PrintSink {
    fn plain() -> Self {
        Self {
            usage: None,
            cache: std::sync::Mutex::new((0, 0)),
            pending: Self::held(),
        }
    }
    fn tracking(cell: Arc<std::sync::Mutex<Option<kernel::ContextPressure>>>) -> Self {
        Self {
            usage: Some(cell),
            cache: std::sync::Mutex::new((0, 0)),
            pending: Self::held(),
        }
    }

    fn held() -> Option<std::sync::Mutex<String>> {
        use std::io::IsTerminal;
        (!std::io::stdout().is_terminal()).then(Default::default)
    }

    fn write(&self, text: &str) {
        match &self.pending {
            Some(pending) => pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push_str(text),
            None => {
                print!("{text}");
                let _ = std::io::stdout().flush();
            }
        }
    }

    /// Writes out the held reply; called before anything else reaches stdout, and when the sink is dropped.
    fn settle(&self) {
        if let Some(pending) = &self.pending {
            let text = std::mem::take(
                &mut *pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            print!("{text}");
            let _ = std::io::stdout().flush();
        }
    }

    /// One line after the turn, and only when a route reported the bucket —
    /// silence about caching is not evidence of none.
    fn report_cache(&self) {
        let Ok((hits, prompt)) = self.cache.lock().map(|cell| *cell) else {
            return;
        };
        if prompt > 0 {
            eprintln!(
                "· {hits} of {prompt} prompt tokens served from cache ({:.0}%)",
                100.0 * hits as f64 / prompt as f64
            );
        }
    }
}

impl kernel::StreamSink for PrintSink {
    fn supports_restart(&self) -> bool {
        true
    }

    fn restarted(&self) {
        match &self.pending {
            Some(pending) => pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear(),
            None => {
                println!("\n[Previous response incomplete: restarting the response]\n");
                let _ = std::io::stdout().flush();
            }
        }
    }

    fn notice(&self, text: &str) {
        eprintln!("· {text}");
    }
    fn text(&self, delta: &str) {
        self.write(delta);
    }
    fn reasoning(&self, delta: &str) {
        self.write(&format!("\x1b[2;3m{delta}\x1b[0m"));
    }
    fn tool_call(&self, tool: &str, args: &serde_json::Value) {
        self.settle();
        println!("\n⏺ {tool}{}", salient_arg(tool, args));
    }
    /// Counted only when the route reports the bucket — a run must be able to
    /// tell "this endpoint does not cache" from "it was never asked".
    fn usage(&self, usage: &kernel::Usage) {
        if let (Some(cached), Ok(mut cell)) = (usage.cached_prompt_tokens, self.cache.lock()) {
            cell.0 += u64::from(cached);
            cell.1 += u64::from(usage.prompt_tokens);
        }
    }
    fn tool_result(&self, tool: &str, ok: bool, payload: &serde_json::Value) {
        self.settle();
        let failure = result_failure(tool, payload);
        if !ok || failure.is_some() {
            let err = failure.unwrap_or_else(|| "error".into());
            println!("  ⎿ \x1b[31m✗ {tool}: {err}\x1b[0m");
        } else if let Some(diff) = payload.get("diff").and_then(|v| v.as_str()) {
            for line in diff.lines() {
                if line.starts_with('+') && !line.starts_with("+++") {
                    println!("\x1b[32m{line}\x1b[0m");
                } else if line.starts_with('-') && !line.starts_with("---") {
                    println!("\x1b[31m{line}\x1b[0m");
                } else {
                    println!("{line}");
                }
            }
        } else {
            println!("  ⎿ {tool}: {}", result_summary(tool, payload));
        }
    }
    fn compaction(&self, before: u32, after: u32, summarized: bool, _summary: Option<&str>) {
        self.settle();
        let how = if summarized { "summarized" } else { "pruned" };
        println!("\n↯ {how} context {before}→{after} tokens");
    }
    fn context_pressure(&self, pressure: kernel::ContextPressure) {
        if let Some(c) = &self.usage {
            *c.lock().unwrap() = Some(pressure);
        }
    }
    fn verify(&self, ok: bool, summary: &str) {
        self.settle();
        if ok {
            println!("\n\x1b[32m✔ verify: {summary}\x1b[0m");
        } else {
            println!("\n\x1b[31m✗ verify: {summary}\x1b[0m");
        }
    }
}

impl Drop for PrintSink {
    fn drop(&mut self) {
        self.settle();
    }
}

/// Pick one useful input value for a compact tool label.
fn salient_arg(tool: &str, args: &serde_json::Value) -> String {
    // First key present wins, so one tool covering several verbs still labels
    // each of them with the argument that identifies the call.
    let keys: &[&str] = match tool {
        "read" | "write" | "edit" | "ls" | "code" => &["path", "symbol"],
        "shell.exec" => &["command"],
        "web" => &["query", "url"],
        "grep" | "glob" => &["pattern"],
        "skill" => &["name"],
        "skill.save" => &["name", "query", "source"],
        "agent.spawn" => &["objective", "agent"],
        "agent" => &["agent"],
        "memory" => &["name", "query"],
        _ => &[],
    };
    let val = keys
        .iter()
        .find_map(|key| args.get(key).and_then(|v| v.as_str()))
        .or_else(|| {
            args.as_object()
                .and_then(|o| o.values().find_map(|v| v.as_str()))
        });
    match val {
        Some(v) => {
            let short: String = v.chars().take(60).collect();
            let ell = if v.chars().count() > 60 { "…" } else { "" };
            format!("({short}{ell})")
        }
        None => String::new(),
    }
}

/// Surface failures consistently in live, resumed and non-interactive output.
fn result_failure(tool: &str, p: &serde_json::Value) -> Option<String> {
    if let Some(error) = p.get("error").and_then(|v| v.as_str()) {
        return Some(error.to_string());
    }
    // Kernel policy denials use this exact envelope. A reason embedded in an
    // otherwise successful structured result is not automatically an error.
    if p.as_object().is_some_and(|o| o.len() == 1)
        && let Some(reason) = p.get("reason").and_then(|v| v.as_str())
    {
        return Some(reason.to_string());
    }
    if tool == "shell.exec"
        && let Some(code) = p.get("exit_code").and_then(|v| v.as_i64())
        && code != 0
    {
        let detail = ["stderr", "stdout"]
            .iter()
            .find_map(|key| {
                p.get(key)?
                    .as_str()?
                    .lines()
                    .find(|line| !line.trim().is_empty())
            })
            .unwrap_or("");
        let detail: String = detail.chars().take(240).collect();
        return Some(if detail.is_empty() {
            format!("exit {code}")
        } else {
            format!("exit {code}: {detail}")
        });
    }
    None
}

fn result_summary(tool: &str, p: &serde_json::Value) -> String {
    let u = |k: &str| p.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
    let s = |k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let chars = |k: &str| {
        p.get(k)
            .and_then(|v| v.as_str())
            .map(|x| x.len())
            .unwrap_or(0)
    };
    let arr = |k: &str| {
        p.get(k)
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0)
    };
    match tool {
        "grep" => {
            let t = p
                .get("truncated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            format!(
                "{} matches{}",
                u("count"),
                if t { " (truncated)" } else { "" }
            )
        }
        "read" => format!("{} chars", chars("content")),
        "ls" => format!("{} entries", arr("entries")),
        "write" => format!("wrote {}", s("path")),
        "edit" => format!("edited {}", s("path")),
        // One tool, three shapes: a search answers with a count, a fetch with a
        // page, a crawl with pages.
        "web" => {
            let title = s("title");
            let len = chars("content");
            match (p.get("count"), title.is_empty(), len) {
                (Some(_), true, 0) => format!("{} results", u("count")),
                (_, true, _) => format!("{len} chars"),
                _ => format!("{title} ({len} chars)"),
            }
        }
        "shell.exec" => {
            let first = s("stdout")
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("");
            let peek: String = first.chars().take(80).collect();
            match p.get("exit_code").and_then(|v| v.as_i64()) {
                Some(c) if peek.is_empty() => format!("exit {c}"),
                Some(c) => format!("exit {c} · {peek}"),
                None => "ran".into(),
            }
        }

        _ => "ok".into(),
    }
}

/// Detect legacy repository-local state without importing untrusted logs,
/// artifacts, databases, or symlink targets into machine-local authority.
fn warn_legacy_state(cwd: &std::path::Path, state: &std::path::Path) {
    runtime::workspace::warn_legacy_state(cwd, state, &Stderr);
}

fn print_sessions(log: &store::SqliteLog) -> Result<()> {
    let mut sessions = log.list_sessions()?;
    sessions.retain(|session| session.parent.is_none());
    if sessions.is_empty() {
        println!("No sessions yet in this workspace.");
        return Ok(());
    }
    println!("Sessions in this workspace (newest first):\n");
    for s in &sessions {
        let when = chrono::DateTime::from_timestamp(s.last_ts as i64, 0)
            .map(|d| {
                d.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_default();
        println!("  {}", s.id);
        println!("    {when} · {} events · {}", s.events, s.title);
    }
    println!("\nResume:  medha --resume <id>   (or  medha --continue  for the most recent)");
    Ok(())
}

/// Rebuild the requested session, or return `None` for a fresh start.
/// Run the scrolling terminal session.
#[allow(clippy::too_many_arguments)]
async fn run_repl<P, L>(
    kernel: &Kernel<P, L>,
    session: &Session,
    system: String,
    model: &str,
    max_ctx: Option<u32>,
    base_budget: kernel::Budget,
    agent_budget: kernel::BudgetHandle,
    resumed: Vec<Message>,
) -> Result<()>
where
    P: kernel::Provider,
    L: kernel::EventLog,
{
    use rustyline::DefaultEditor;
    use rustyline::error::ReadlineError;

    println!("MEDHA — interactive session. /help for commands, /exit to quit.\n");
    let mut session = session.clone();
    let mut rl = DefaultEditor::new()?;
    let mut transcript = session_transcript(system, resumed);

    let usage = Arc::new(std::sync::Mutex::new(None));

    loop {
        let prompt_str = pressure_prompt(*usage.lock().unwrap());
        match rl.readline(&prompt_str) {
            Ok(line) => {
                let line = line.trim().to_string();
                if line.is_empty() {
                    continue;
                }
                let _ = rl.add_history_entry(line.as_str());

                if let Some(cmd) = line.strip_prefix('/') {
                    let cmd = cmd.trim();
                    let (name, rest) = cmd.split_once(char::is_whitespace).unwrap_or((cmd, ""));
                    if name == "protected" {
                        if let Some(id) = rest.trim().strip_prefix("allow ") {
                            match kernel.egress.mutations.allow(id.trim()).await {
                                Ok(_) => println!("Applied this exact protected change once."),
                                Err(error) => eprintln!("{error}"),
                            }
                        } else if let Some(id) = rest.trim().strip_prefix("dismiss ") {
                            if let Err(error) = kernel.egress.mutations.dismiss(id.trim()) {
                                eprintln!("{error}");
                            }
                        } else {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&kernel.egress.mutations.reviews())?
                            );
                        }
                        continue;
                    }
                    if name == "outbound" {
                        if let Some(id) = rest.trim().strip_prefix("allow ") {
                            match kernel.egress.approve(id.trim()) {
                                Ok(()) => println!(
                                    "Approved this exact payload for one send. Retry the blocked request to use it."
                                ),
                                Err(error) => eprintln!("{error}"),
                            }
                        } else {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&kernel.egress.reviews())?
                            );
                        }
                        continue;
                    }
                    if name == "trust" {
                        let argument = match rest.trim() {
                            "" => "--yes",
                            "--revoke" => "--revoke",
                            _ => {
                                println!("usage: /trust [--revoke]");
                                continue;
                            }
                        };
                        if let Err(error) = run_trust_command(&[argument.to_owned()]).await {
                            eprintln!("{error}");
                        }
                        continue;
                    }
                    if name == "plan" || name == "mode" {
                        let choice = if name == "plan" { "plan" } else { rest.trim() };
                        if choice.is_empty() {
                            println!(
                                "mode: {}. /mode plan|careful|normal|autopilot",
                                session.autonomy.as_str()
                            );
                        } else {
                            match kernel::AutonomyLevel::parse(choice) {
                                Ok(level) => {
                                    kernel.policy.operator_autonomy(level);
                                    session.autonomy = level;
                                    println!("mode: {}", level.as_str());
                                }
                                Err(error) => println!("{error}"),
                            }
                        }
                        continue;
                    }
                    if name == "think" {
                        println!(
                            "{}",
                            apply_think_command(kernel.provider.as_ref(), rest.trim())
                        );
                        continue;
                    }
                    if name == "effort" {
                        println!(
                            "{}",
                            apply_effort_command(kernel.provider.as_ref(), rest.trim())
                        );
                        continue;
                    }
                    if name == "reasoning" {
                        let rest = rest.trim();
                        let message = match rest.strip_prefix("effort ") {
                            Some(level) => apply_effort_command(kernel.provider.as_ref(), level),
                            None => apply_think_command(kernel.provider.as_ref(), rest),
                        };
                        println!("{message}");
                        continue;
                    }
                    match cmd {
                        "exit" | "quit" => break,
                        "help" => print_help(),
                        "clear" => {
                            transcript.truncate(1); // keep the system message
                            *usage.lock().unwrap() = None;
                            println!("(conversation cleared)");
                        }
                        "status" => print_status(model, max_ctx, *usage.lock().unwrap()),
                        other => println!("unknown command: /{other}   (try /help)"),
                    }
                    continue;
                }

                transcript.push(Message::user(line));
                let sink = PrintSink::tracking(usage.clone());
                let budget = task_budget(&base_budget, &agent_budget);
                let ran = kernel
                    .run_session(&session, transcript.clone(), budget, &sink, None)
                    .await;
                sink.settle();
                match ran {
                    Ok((updated, kernel::StopReason::Budget(stop))) => {
                        transcript = updated;
                        println!(
                            "\n(stopped: {} reached — say \"continue\" or raise the limit)",
                            stop.label()
                        );
                    }
                    Ok((updated, kernel::StopReason::VerificationFailed)) => {
                        transcript = updated;
                        eprintln!(
                            "completion blocked: required verification failed; continue to fix it"
                        );
                    }
                    Ok((updated, _)) => {
                        transcript = updated;
                        println!(); // separate the answer from the next prompt
                    }
                    Err(e) => {
                        let (error, history) = failed_turn_history(
                            kernel.log.as_ref(),
                            &session,
                            &transcript,
                            e.to_string(),
                        )
                        .await;
                        if let Some(history) = history {
                            transcript = history;
                        }
                        eprintln!("error: {error}");
                    }
                }
            }
            Err(ReadlineError::Interrupted) => println!("(^C — type /exit to quit)"),
            Err(ReadlineError::Eof) => break,
            Err(e) => {
                eprintln!("input error: {e}");
                break;
            }
        }
    }
    kernel
        .observe_hook(
            &session,
            kernel::HookPoint::SessionEnd,
            serde_json::json!({ "source": "repl" }),
        )
        .await;
    println!("bye.");
    Ok(())
}

fn print_help() {
    println!(
        "commands:\n  \
         /help                        show this\n  \
         /status                      model, context window, current pressure\n  \
         /trust [--revoke]             trust this checkout and shown settings, or revoke both\n  \
         /reasoning [on|off|auto|status]  control reasoning\n  \
         /effort LEVEL (auto|none|minimal|low|medium|high|xhigh|max|ultra)\n\
                                      set reasoning depth (turns thinking on)\n  \
         /plan                        investigate without edits or commands\n  \
         /mode plan|careful|normal|autopilot  choose execution mode\n  \
         /clear                       reset the conversation (keep system prompt)\n  \
         /exit                        quit (also Ctrl-D)\n\
         anything else is sent to the agent."
    );
}

/// Display label for a reasoning-effort setting.
pub(crate) fn effort_label(e: Option<kernel::ReasoningEffort>) -> &'static str {
    e.map(kernel::ReasoningEffort::as_str).unwrap_or("auto")
}

/// Apply `/think`; reasoning effort remains a separate setting.
fn apply_think_command<P: kernel::Provider>(provider: &P, args: &str) -> String {
    match args.trim() {
        "" | "status" => think_status(provider),
        "on" => match provider.set_reasoning(reasoning_on_config(provider)) {
            Ok(()) => think_status(provider),
            Err(error) => format!("thinking unchanged: {error}"),
        },
        "auto" | "default" => match provider.set_reasoning(kernel::ReasoningConfig::default()) {
            Ok(()) => think_status(provider),
            Err(error) => format!("thinking unchanged: {error}"),
        },
        "off" => {
            match provider.set_reasoning(kernel::ReasoningConfig {
                enabled: Some(false),
                effort: None,
            }) {
                Ok(()) => think_status(provider),
                Err(error) => format!("thinking unchanged: {error}"),
            }
        }
        other => format!(
            "usage: /think [on|off|status]  (got '{other}') — use /effort for reasoning level"
        ),
    }
}

fn think_status<P: kernel::Provider>(provider: &P) -> String {
    let cfg = provider.reasoning();
    let enabled = match cfg.enabled {
        Some(true) => "on",
        Some(false) => "off",
        None => "server default",
    };
    format!(
        "thinking: {enabled}  |  effort: {}",
        effort_label(cfg.effort)
    )
}

pub(crate) fn apply_effort_command<P: kernel::Provider>(provider: &P, args: &str) -> String {
    let config = match kernel::ReasoningConfig::from_effort_text(args) {
        Ok(config) => config,
        Err(error) => return error,
    };
    match provider.set_reasoning(config) {
        Ok(()) => format!(
            "{}{}",
            think_status(provider),
            if provider.reasoning_support() == kernel::ReasoningSupport::Unknown {
                " — requested; model support is unverified"
            } else {
                ""
            }
        ),
        Err(error) => format!("effort unchanged: {error}"),
    }
}

/// Render the compiler's current pressure without inventing a second budget.
fn pressure_prompt(pressure: Option<kernel::ContextPressure>) -> String {
    match pressure.and_then(|p| p.percent().map(|pct| (p, pct))) {
        Some((p, pct)) => format!(
            "medha [{}{pct}% ctx]› ",
            if p.quality == kernel::TokenCountQuality::Authoritative {
                ""
            } else {
                "~"
            }
        ),
        None => "medha› ".to_string(),
    }
}

fn print_status(model: &str, max_ctx: Option<u32>, pressure: Option<kernel::ContextPressure>) {
    println!("model: {model}");
    match pressure {
        Some(p) => println!(
            "context: {} input tokens ({:?}); input ceiling {:?}, usable {:?}",
            p.input_tokens, p.quality, p.input_limit, p.usable_input_tokens
        ),
        None => match max_ctx {
            Some(mc) => println!("context: {mc} configured window; no request measured yet"),
            None => println!(
                "context: window unknown; proactive compaction unavailable (set MEDHA_MAX_CTX)"
            ),
        },
    }
}

#[cfg(test)]
mod migration_tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("medha-mig-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn never_imports_repository_local_runtime_state() {
        let root = tmp();
        let (cwd, state) = (root.join("ws"), root.join("state"));
        let legacy = cwd.join(".medha");
        std::fs::create_dir_all(legacy.join("logs")).unwrap();
        std::fs::create_dir_all(legacy.join("artifacts")).unwrap();
        std::fs::create_dir_all(legacy.join("snapshots")).unwrap();
        std::fs::create_dir_all(legacy.join("skills").join("mine")).unwrap();
        std::fs::write(legacy.join("events.db"), b"DB").unwrap();
        std::fs::write(legacy.join("events.db-wal"), b"WAL").unwrap();
        std::fs::write(legacy.join("events.db-shm"), b"SHM").unwrap();
        std::fs::write(legacy.join("logs").join("medha.log"), b"log").unwrap();
        std::fs::write(legacy.join("artifacts").join("deadbeef"), b"artifact").unwrap();
        std::fs::write(legacy.join("snapshots").join("snapshot"), b"snapshot").unwrap();
        std::fs::write(legacy.join("trust.lock"), b"repository grant").unwrap();
        std::fs::write(legacy.join("skills").join("mine").join("SKILL.md"), "x").unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("sentinel"), b"machine local").unwrap();

        warn_legacy_state(&cwd, &state);

        for name in [
            "events.db",
            "events.db-wal",
            "events.db-shm",
            "artifacts",
            "snapshots",
            "logs",
            "trust.lock",
        ] {
            assert!(
                std::fs::symlink_metadata(legacy.join(name)).is_ok(),
                "untrusted source {name} must remain untouched"
            );
            assert!(
                std::fs::symlink_metadata(state.join(name)).is_err(),
                "untrusted {name} reached machine-local state"
            );
        }
        assert_eq!(
            std::fs::read(state.join("sentinel")).unwrap(),
            b"machine local"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn legacy_symlinks_are_detected_without_being_followed() {
        use std::os::unix::fs::symlink;

        let root = tmp();
        let cwd = root.join("ws");
        let state = root.join("state");
        let legacy = cwd.join(".medha");
        let outside_db = root.join("outside.db");
        let outside_artifacts = root.join("outside-artifacts");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&outside_artifacts).unwrap();
        std::fs::write(&outside_db, b"not a Medha database").unwrap();
        std::fs::write(outside_artifacts.join("secret"), b"host data").unwrap();
        symlink(&outside_db, legacy.join("events.db")).unwrap();
        symlink(&outside_artifacts, legacy.join("artifacts")).unwrap();

        warn_legacy_state(&cwd, &state);

        assert!(
            std::fs::symlink_metadata(legacy.join("events.db"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            std::fs::symlink_metadata(legacy.join("artifacts"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!state.exists(), "detection must not create trusted state");
        assert_eq!(std::fs::read(&outside_db).unwrap(), b"not a Medha database");
        assert_eq!(
            std::fs::read(outside_artifacts.join("secret")).unwrap(),
            b"host data"
        );
        std::fs::remove_dir_all(&root).ok();
    }
}

#[cfg(test)]
mod approve_list_tests {
    use super::approve_list_from;

    fn approved(override_: &str) -> Vec<String> {
        approve_list_from(Vec::new(), override_)
    }

    #[test]
    fn delegation_is_gated_out_of_the_box() {
        let approved = approved("");
        assert!(approved.contains(&"agent.spawn".to_string()));
        assert!(approved.contains(&"shell.exec".to_string()));
    }

    /// Looking at a child, steering it or messaging it spends nothing, so the
    /// tool holding those verbs must never be in the approve list.
    #[test]
    fn addressing_a_running_agent_is_never_gated() {
        let approved = approved("");
        for free in ["agent", "agent.apply", "read"] {
            assert!(!approved.contains(&free.to_string()), "{free} was gated");
        }
    }

    #[test]
    fn the_autonomous_escape_hatch_still_clears_everything() {
        assert!(approved("none").is_empty());
    }

    /// A lock file naming a tool that no longer exists reads as a configured
    /// gate and behaves as no gate at all, so it has to be reported.
    #[test]
    fn an_approve_entry_matching_no_tool_is_reported() {
        let registered: std::collections::HashSet<String> =
            ["edit", "skill.save"].map(String::from).into();
        let approve = ["fs.write".to_string(), "edit".to_string()];
        assert_eq!(
            super::unknown_approvals(&approve, &registered),
            ["fs.write"],
            "a name nothing answers to must not pass silently"
        );
        assert!(
            super::unknown_approvals(&["edit".into()], &registered).is_empty(),
            "a live name is not a warning"
        );
    }
}

#[cfg(test)]
mod recent_write_tests {
    use super::*;
    use kernel::{Event, EventLog, Observation, Session, TrustLabel};
    use serde_json::json;

    async fn append_write(
        log: &store::SqliteLog,
        session: &Session,
        path: &str,
        ts: f64,
    ) -> ulid::Ulid {
        let observation = Observation::ok(
            ulid::Ulid::new().to_string(),
            json!({ "path": path, "snapshot": "snapshot" }),
        );
        let mut event = Event::tool_obs(session, &observation, TrustLabel::Tool);
        event.ts = ts;
        log.append(event).await.unwrap().id
    }

    #[tokio::test]
    async fn recent_writes_orders_globally_before_applying_limit() {
        let dir = std::env::temp_dir().join(format!("medha-recent-writes-{}", ulid::Ulid::new()));
        let log = store::SqliteLog::open(dir.join("events.db")).unwrap();
        let older_active_session = Session::new();
        let newer_write_session = Session::new();

        append_write(&log, &older_active_session, "old.txt", 1.0).await;
        let newest = append_write(&log, &newer_write_session, "new.txt", 3.0).await;

        let mut later_non_write = Event::user_message(&older_active_session, "still active");
        later_non_write.ts = 4.0;
        log.append(later_non_write).await.unwrap();

        let writes = recent_writes(&log, 1).await;
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].id, newest);
        assert_eq!(writes[0].path, "new.txt");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn recent_writes_does_not_assume_row_order_matches_timestamp_order() {
        let dir = std::env::temp_dir().join(format!("medha-recent-writes-{}", ulid::Ulid::new()));
        let log = store::SqliteLog::open(dir.join("events.db")).unwrap();
        let session = Session::new();

        let newest = append_write(&log, &session, "newest-by-time.txt", 10.0).await;
        append_write(&log, &session, "later-row-older-time.txt", 1.0).await;

        let writes = recent_writes(&log, 1).await;
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].id, newest);
        assert_eq!(writes[0].path, "newest-by-time.txt");
        std::fs::remove_dir_all(dir).ok();
    }
}

#[cfg(test)]
mod reasoning_cli_tests {
    use super::*;
    #[test]
    fn planning_and_verification_flags_are_validated() {
        assert!(
            Cli::try_parse_from(["medha", "--plan", "inspect"])
                .unwrap()
                .plan
        );
        assert!(
            Cli::try_parse_from(["medha", "--require-verify", "fix"])
                .unwrap()
                .require_verify
        );
        assert_eq!(
            Cli::try_parse_from(["medha", "--mode", "plan"])
                .unwrap()
                .mode,
            Some(kernel::AutonomyLevel::Plan)
        );
        assert!(Cli::try_parse_from(["medha", "--mode", "yoloo"]).is_err());
        assert!(Cli::try_parse_from(["medha", "--plan", "--mode", "normal"]).is_err());
    }

    #[test]
    fn saved_reasoning_on_selects_a_supported_effort() {
        let profile = providers::ProviderProfile::openai_chat(
            "http://localhost/v1",
            "test",
            providers::AuthKind::None,
        );
        let provider = providers::ProviderClient::from_profile(profile, "").unwrap();
        let saved = lockfile::MedhaLock::parse("[reasoning]\nenabled = true").unwrap();
        let config = normalize_reasoning_on(&provider, saved.reasoning.to_config().unwrap());
        assert_eq!(config.effort, Some(kernel::ReasoningEffort::Medium));
        assert!(provider.set_reasoning(config).is_ok());
    }

    #[test]
    fn cli_accepts_extended_levels_and_rejects_typos() {
        for level in [
            "auto", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ] {
            let cli =
                Cli::try_parse_from(["medha", "--effort", level, "inspect this project"]).unwrap();
            assert_eq!(
                cli.reasoning_effort.unwrap(),
                kernel::ReasoningConfig::from_effort_text(level).unwrap()
            );
            assert_eq!(cli.prompt, ["inspect this project"]);
        }
        assert!(Cli::try_parse_from(["medha", "--effort", "extreme"]).is_err());
    }
}
