use super::*;

pub(super) struct Input<'a> {
    pub kernel: &'a Kernel<ProviderClient, store::SqliteLog>,
    pub session: &'a mut Session,
    pub model_profiles: &'a Arc<std::sync::Mutex<config::Config>>,
    pub known_tools: &'a std::collections::HashSet<String>,
    pub persona_file: &'a Option<context::ctxfiles::CtxFile>,
    pub startup_context: &'a [context::ctxfiles::CtxFile],
    pub scratch: &'a Option<sandbox::Scratch>,
    /// The chat's command backend, as `WorkspaceSandbox::backend_label` names it.
    pub sandbox: &'a str,
    pub live_context: &'a crate::project_session::LiveContext,
    pub agent_session: &'a tools::SessionHandle,
    pub agent_control: &'a Option<Arc<orchestrator::AgentControl>>,
    pub log: &'a store::SqliteLog,
    pub memory_store: &'a memory::MemoryProjection,
    pub autonomy: kernel::AutonomyLevel,
    pub verify_required: bool,
    /// No one can answer the model's questions.
    pub unattended: bool,
}

/// What only this chat has, sent before its first message so every chat's system prompt is the same.
pub(super) fn scratch_note(scratch: &Option<sandbox::Scratch>) -> Option<String> {
    let scratch = scratch.as_ref()?;
    Some(format!(
        "<environment>\nScratch folder: {}\n</environment>\n\n",
        file_ops::shown(scratch.path()).display()
    ))
}

pub(super) async fn build(setup: &Setup<'_>, input: Input<'_>) -> Result<String> {
    let Setup {
        lock, cwd, notices, ..
    } = *setup;
    let Input {
        kernel,
        session,
        model_profiles,
        known_tools,
        persona_file,
        startup_context,
        scratch,
        sandbox,
        live_context,
        agent_session,
        agent_control,
        log,
        memory_store,
        autonomy,
        verify_required,
        unattended,
    } = input;
    let configured_persona = model_profiles
        .lock()
        .ok()
        .and_then(|c| c.agent.identity.clone());
    let persona = persona_file
        .as_ref()
        .filter(|file| !file.blocked())
        .map(|file| file.content.as_str())
        .or(configured_persona.as_deref());
    if let Some(file) = persona_file.as_ref().filter(|file| file.blocked()) {
        notices.say(&file.content);
    }
    let mut system = context::identity::system_prompt_for_tools(persona, known_tools, unattended);
    // What follows changes per chat or per day; this start is the same for all.
    kernel.provider.stable_system_start(&system);
    // Give time-sensitive requests an explicit clock and workspace.
    let today = chrono::Local::now().format("%A, %-d %B %Y").to_string();
    // The path is named before the first message (`scratch_note`); only what is the same for every chat is here.
    let scratch_line = scratch.as_ref().map_or_else(String::new, |_| {
        format!(
            "\n- Scratch folder: named before the conversation's first message (this chat's own; \
             removed after {} days unused, and the system may clear it sooner, on restart or by its \
             own temp cleanup, so keep anything that must last in the workspace). Put throwaway \
             files, test repositories and experiments there, never in the workspace or /tmp; file \
             tools and shell commands can use it without asking.",
            sandbox::scratch::IDLE_DAYS
        )
    });
    let sandbox_line = format!("\n- Sandbox: {}", sandbox_text(sandbox));
    system.push_str(&format!(
        "\n\nEnvironment:\n- Today's date: {today}\n- Workspace: {}{scratch_line}{sandbox_line}\n\nFor anything \
         time-sensitive (news, prices, \"latest\"/\"recent\"/\"today\"), use the current \
         date above — do not assume an older year in your searches or answers.",
        file_ops::shown(cwd).display()
    ));
    let project_context = context::ctxfiles::render_startup(startup_context);
    if !project_context.is_empty() {
        system.push_str("\n\n");
        system.push_str(&project_context);
    }
    live_context.bind_project_slot(context::identity::ProjectSlot::after(&system));
    if let Ok(mut slot) = agent_session.lock() {
        *slot = Some(session.id);
    }
    // Settle durable dispatches left without a terminal event after a crash.
    if let Some(control) = &agent_control {
        match control.reap_abandoned(session.id).await {
            0 => {}
            n => notices.say(&format!(
                "note: {n} background agent(s) from a previous run never recorded a result — \
                 reported as unknown; their transcripts are still readable"
            )),
        }
        // A writer's diff outlives the process that produced it: it sits outside
        // the repository until a human accepts it, and the outbox still owes it
        // after a restart. The status line counts only what this process is
        // holding, which is nothing yet — so without saying it here, finished work
        // waits silently and is found by remembering to go looking.
        match control.outstanding().await.len() {
            0 => {}
            n => notices.say(&format!(
                "note: {n} agent patch(es) from an earlier run are still waiting for you — \
                 review them with /agents"
            )),
        }
    }
    if lock.memory.enabled {
        // Held from reading the log to the rebuild, so a memory another chat is saving is never erased by it.
        let lease = kernel::EventLog::acquire_mutation_lease(log, "memory:*").await?;
        // Project memory is every chat's, a branch's included; a fork's copies of its parent's events count once.
        memory_store.rebuild_project(log.memory_events()?.into_iter())?;
        drop(lease);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0);
        let k3 = memory::recall::compile_k3_snapshot(
            memory_store,
            lock.memory.k3_budget_tokens,
            now,
            lock.memory.stale_after_days,
            known_tools,
        )?;
        system = live_context.replace_memory(&k3.text);
        if !k3.text.is_empty() {
            kernel.record_with_first_message(kernel::OpeningContext {
                path: "memory recall index".into(),
                content: k3.text.clone(),
                blocked: false,
                trust: k3.trust,
            });
        }
    }
    session.autonomy = autonomy;
    if autonomy == kernel::AutonomyLevel::Plan {
        notices.say("Plan mode: read-only investigation; /mode careful enables implementation.");
    }
    if verify_required {
        notices.say(
            "Required verification: completion must pass the configured check (skipped in Plan mode).",
        );
    }
    for file in startup_context.iter().chain(persona_file.iter()) {
        kernel.record_with_first_message(kernel::OpeningContext {
            path: file.path.display().to_string(),
            content: file.content.clone(),
            blocked: file.blocked(),
            trust: if file.global {
                kernel::TrustLabel::User
            } else {
                kernel::TrustLabel::Workspace
            },
        });
    }
    Ok(system)
}

/// What shell commands may reach, said for the backend this chat really has, never assumed.
fn sandbox_text(backend: &str) -> &'static str {
    match backend {
        "native" => {
            "shell commands may write the workspace, the scratch folder and a private home ($HOME, \
             $TMPDIR and tool caches point there), and read those plus system and installed-tool \
             folders. All else, the user's home and the system temp folder included, is closed \
             until named in `read_paths` or `write_paths` and approved by the user."
        }
        "container" => {
            "shell commands run inside a container that sees the workspace at /workspace; nothing \
             else of the user's machine is shared with it."
        }
        "ssh" => "shell commands run on a remote machine over SSH, not on the user's own.",
        "unavailable" => "none available here, so shell commands cannot run.",
        _ => {
            "none; shell commands run with the user's own access to this machine, so anything \
             outside the workspace is theirs to approve before you change it."
        }
    }
}
