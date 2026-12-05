//! Regression tests for bugs found in real use, each recreating the scenario it was found in.
use super::*;
use kernel::EventLog;

/// The chat's events as the backend logged them.
async fn logged(world: &World, chat: &str) -> Vec<kernel::Event> {
    let state = std::fs::read_dir(world.home().join("projects"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.join("events.db").is_file())
        .unwrap();
    let log = store::SqliteLog::open(state.join("events.db")).unwrap();
    log.events(chat.parse().unwrap()).await
}

pub(crate) fn git(folder: &Path, args: &[&str]) {
    let done = Command::new("git")
        .args(args)
        .current_dir(folder)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(done.status.success(), "git {args:?}: {done:?}");
}

/// A repository on `main` with `a.txt` and `c.txt`, and a branch `other` where `c.txt` differs.
#[cfg(unix)]
fn two_branch_repo(folder: &Path) {
    git(folder, &["init", "-q", "-b", "main"]);
    std::fs::write(folder.join("a.txt"), "a0\n").unwrap();
    std::fs::write(folder.join("b.txt"), "b0\n").unwrap();
    std::fs::write(folder.join("c.txt"), "main\n").unwrap();
    git(folder, &["add", "."]);
    git(folder, &["commit", "-qm", "start"]);
    git(folder, &["checkout", "-qb", "other"]);
    std::fs::write(folder.join("c.txt"), "other\n").unwrap();
    git(folder, &["commit", "-qam", "other"]);
    git(folder, &["checkout", "-q", "main"]);
}

/// Sends a plain first message, the point every rewind below returns to.
async fn first_message(client: &mut Client, chat: &str) {
    client.send(chat, "Hi").await;
    client.until(|frame| kind(frame, "turn.done")).await;
}

#[cfg(unix)]
async fn rewind_to_first(client: &mut Client, chat: &str) -> (Value, Value) {
    let points = client
        .ask("session.rewind.points", Some(chat), json!({}))
        .await;
    let first = points["result"]["points"][0].clone();
    let rewound = client
        .ask(
            "session.rewind",
            Some(chat),
            json!({"at": first["id"], "scope": "both"}),
        )
        .await;
    (first, rewound)
}

fn read(folder: &Path, name: &str) -> String {
    std::fs::read_to_string(folder.join(name)).unwrap()
}

/// A rewind restores only the model's own project edits: never Git's changes, never files outside the project.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rewind_restores_the_models_own_edits_not_gits_and_never_asks_for_outside_files() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("project");
    let outside = world.folder("elsewhere");
    std::fs::write(outside.join("probe.py"), "old\n").unwrap();
    two_branch_repo(&folder);
    let chat = client.open(&folder).await;
    first_message(&mut client, &chat).await;
    let checkout = json!({"command": "git checkout -q other", "network": false});
    let edit = json!({"path": "a.txt", "content": "a1\n"});
    let probe_path = outside.join("probe.py");
    let probe = json!({"path": probe_path, "content": "new\n"});
    scripted(
        &mut client,
        &world,
        &chat,
        &[
            format!("shell_exec {checkout}"),
            format!("read {}", json!({"path": "a.txt"})),
            format!("write {edit}"),
            format!("read {}", json!({"path": probe_path})),
            format!("write {probe}"),
        ],
    )
    .await;
    assert_eq!(read(&folder, "c.txt"), "other\n");
    assert_eq!(read(&folder, "a.txt"), "a1\n", "the model's edit landed");
    assert_eq!(
        read(&outside, "probe.py"),
        "new\n",
        "the outside write landed"
    );
    client.events.clear();
    let (first, rewound) = rewind_to_first(&mut client, &chat).await;
    assert_eq!(
        first["files"], 1,
        "only the model's own project edit is offered: {first}"
    );
    assert!(rewound.get("error").is_none(), "{rewound}");
    assert_eq!(read(&folder, "a.txt"), "a0\n", "the model's edit is undone");
    assert_eq!(
        read(&folder, "c.txt"),
        "other\n",
        "Git's change is left to Git"
    );
    assert_eq!(
        read(&outside, "probe.py"),
        "new\n",
        "outside the project is not touched"
    );
    let asked = client
        .events
        .iter()
        .find(|frame| frame["params"]["frame"]["method"] == "approval");
    assert!(asked.is_none(), "rewind asked for approval: {asked:?}");
}

/// A rewind that cannot restore every file changes none and makes no branch.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rewind_that_cannot_finish_changes_no_file_and_makes_no_branch() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("project");
    two_branch_repo(&folder);
    let chat = client.open(&folder).await;
    first_message(&mut client, &chat).await;
    let both = json!({"command": "echo a1 > a.txt && echo b1 > b.txt", "network": false});
    scripted(&mut client, &world, &chat, &[format!("shell_exec {both}")]).await;
    // The person edits b.txt after the command, so it must not be overwritten, and so a.txt must not be either.
    std::fs::write(folder.join("b.txt"), "mine\n").unwrap();
    let chats_before = logged_chats(&world).await;
    let (_, rewound) = rewind_to_first(&mut client, &chat).await;
    assert_eq!(
        rewound["error"]["message"],
        "Nothing was rewound: b.txt changed after Medha's change, and putting it back would overwrite that. \
         No file was changed and no branch was made.",
        "{rewound}"
    );
    assert_eq!(
        read(&folder, "a.txt"),
        "a1\n",
        "nothing is restored when one file cannot be"
    );
    assert_eq!(read(&folder, "b.txt"), "mine\n");
    assert_eq!(
        logged_chats(&world).await,
        chats_before,
        "a failed rewind leaves no branch"
    );
}

#[cfg(unix)]
async fn logged_chats(world: &World) -> usize {
    let state = std::fs::read_dir(world.home().join("projects"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.join("events.db").is_file())
        .unwrap();
    store::SqliteLog::open(state.join("events.db"))
        .unwrap()
        .list_sessions()
        .unwrap()
        .len()
}

/// An expired command backup does not stop the model's own edits from being rewound.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_command_backup_still_lets_the_models_own_edit_be_rewound() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("project");
    two_branch_repo(&folder);
    let chat = client.open(&folder).await;
    first_message(&mut client, &chat).await;
    let command = json!({"command": "echo b1 > b.txt", "network": false});
    let edit = json!({"path": "a.txt", "content": "a1\n"});
    scripted(
        &mut client,
        &world,
        &chat,
        &[
            format!("shell_exec {command}"),
            format!("read {}", json!({"path": "a.txt"})),
            format!("write {edit}"),
        ],
    )
    .await;
    assert_eq!(read(&folder, "a.txt"), "a1\n", "the model's edit landed");
    for snapshots in std::fs::read_dir(world.home().join("projects")).unwrap() {
        let copies = snapshots.unwrap().path().join("command-snapshots");
        for entry in std::fs::read_dir(&copies).into_iter().flatten().flatten() {
            if entry.path().is_file() && entry.file_name().len() == 26 {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
    }
    let (_, rewound) = rewind_to_first(&mut client, &chat).await;
    assert!(rewound.get("error").is_none(), "{rewound}");
    assert_eq!(
        read(&folder, "a.txt"),
        "a0\n",
        "the model's own edit is undone"
    );
    assert_eq!(
        read(&folder, "b.txt"),
        "b1\n",
        "the expired one is left and named"
    );
    assert!(rewound.to_string().contains("b.txt"), "{rewound}");
}

/// A memory call without `op` is told each op's fields, and an op name sent as a field is pointed out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_memory_call_without_op_is_told_each_ops_fields() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("project");
    let chat = client.open(&folder).await;
    let fields = json!({
        "name": "clean-workspace-after-task",
        "claim": "User cares about disk space and wants temporary build artifacts, venvs, dependencies and helper scripts deleted after a task.",
        "description": "Clean up temp artifacts after tasks; avoid heavy installs",
        "kind": "preference",
        "scope": "user",
    });
    let mut as_field = fields.clone();
    as_field["write"] = Value::Null;
    scripted(
        &mut client,
        &world,
        &chat,
        &[format!("memory {fields}"), format!("memory {as_field}")],
    )
    .await;
    let missing = result_of(&world, &chat, 0).await.to_string();
    assert!(
        missing.contains("write (name, claim, description, kind)"),
        "{missing}"
    );
    let named = result_of(&world, &chat, 1).await.to_string();
    assert!(named.contains("belongs in op"), "{named}");
}

/// The logged result of a scripted chat's call number `step`, counted from 0.
async fn result_of(world: &World, chat: &str, step: usize) -> Value {
    let id = format!("script_{step}");
    logged(world, chat)
        .await
        .into_iter()
        .find(|event| {
            event.kind == kernel::EventKind::ToolObs && event.payload["intent_id"] == id.as_str()
        })
        .unwrap_or_else(|| panic!("no result for {id}"))
        .payload
}

/// An edit sent with carriage returns the file does not have still lands, and says what was adjusted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_damaged_with_carriage_returns_lands_in_a_file_that_has_none() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("pitch");
    let file = "{\n  \"components\": [\n    { \"id\": \"user\", \"type\": \"person\", \"label\": \"You\", \"pos\": [40, 200], \"size\": [120, 62] },\n    { \"id\": \"cloud\", \"type\": \"external\", \"label\": \"Cloud\", \"sublabel\": \"not used — nothing to call\", \"pos\": [1120, 470], \"size\": [130, 62] }\n  ]\n}\n";
    std::fs::write(folder.join("architecture.json"), file).unwrap();
    let chat = client.open(&folder).await;
    let old = "\r \r \r \r \r{\r \r\"id\r\"\r:\r \r\"cloud\r\"\r,\r \r\"type\r\"\r:\r \r\"external\r\"\r,\r \r\"label\r\"\r:\r \r\"Cloud\r\"\r,\r \r\"sublabel\r\"\r:\r \r\"not\r used\r \r—\r nothing\r to\r call\r\"\r,\r \r\"pos\r\"\r:\r \r[1120\r,\r 470\r]\r,\r \r\"size\r\"\r:\r \r[130\r,\r 62\r]\r \r}";
    let new = old.replace("[1120\r", "[40\r").replace("[130\r", "[126\r");
    let edit =
        json!({"path": "architecture.json", "edits": [{"old_string": old, "new_string": new}]});
    scripted(&mut client, &world, &chat, &[format!("edit {edit}")]).await;
    let result = result_of(&world, &chat, 0).await;
    let now = read(&folder, "architecture.json");
    assert!(
        now.contains("\"pos\": [40, 470], \"size\": [126, 62] }"),
        "{result}"
    );
    assert!(!now.contains('\r'), "no carriage return reaches the file");
    assert!(result.to_string().contains("carriage returns"), "{result}");
}

/// An edit whose `old_string` has every escape doubled is told so and shown the line it meant.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_with_doubled_escapes_is_told_so_and_shown_the_line() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("antarman-pitch");
    let line = r#"  s.addText('\"That sounds like what you described three weeks ago — the quiet when everyone\'s gone. You mentioned that Tuesday too.\"", {"#;
    let file = format!(
        "  }});\n{line}\n    x: 2.0, y: 2.7, w: 7, h: 0.8,\n    fontSize: 14, color: C.text, fontFace: \"Inter\",\n"
    );
    std::fs::write(folder.join("generate.js"), &file).unwrap();
    let chat = client.open(&folder).await;
    let old = r#"  s.addText('\\\"That sounds like what you described three weeks ago — the quiet when everyone\\'s gone. You mentioned that Tuesday too.\\\"\", {"#;
    let new = r#"  s.addText("That sounds like what you described three weeks ago — the quiet when everyone's gone. You mentioned that Tuesday too.", {"#;
    let edit = json!({"path": "generate.js", "old_string": old, "new_string": new});
    scripted(
        &mut client,
        &world,
        &chat,
        &[
            format!("read {}", json!({"path": "generate.js", "limit": 5})),
            format!("edit {edit}"),
        ],
    )
    .await;
    let result = result_of(&world, &chat, 1).await;
    let error = result["payload"]["error"].as_str().unwrap_or_default();
    assert!(error.contains("backslash-escaped quotes"), "{result}");
    assert!(
        error.contains(&format!("2|{line}")),
        "the file's line is shown: {error}"
    );
    assert_eq!(
        read(&folder, "generate.js"),
        file,
        "nothing is guessed into the file"
    );
}

/// A missed edit of a file never read says so and shows the nearest lines to copy from.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missed_edit_of_an_unread_file_says_so_and_shows_the_nearest_lines() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("upsc-prep");
    let line = "**Indian Language (Paper A):** Choose **one** of the languages listed in the 8th Schedule (Hindi, Marathi, Bengali, Telugu, Tamil, Urdu, Gujarati, Kannada, Malayalam, Punjabi, Oriya, Assamese + others — see the CSE-2027 notification for the exact list), at matric standard.";
    let heredoc = format!(
        "cat > strategy.md << 'MDEOF'\n# UPSC CSE 2027\n\n## Mains\n\n{line}\n\n**English (Paper B):** matric standard.\nMDEOF"
    );
    let write = json!({"command": heredoc, "network": false});
    let edit = json!({
        "path": "strategy.md",
        "old_string": line.replace("exact list", "final list"),
        "new_string": line.replace("languages listed in", "languages in"),
    });
    let chat = client.open(&folder).await;
    scripted(
        &mut client,
        &world,
        &chat,
        &[format!("shell_exec {write}"), format!("edit {edit}")],
    )
    .await;
    let result = result_of(&world, &chat, 1).await;
    let error = result["payload"]["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("No read in this chat shows this file's current text."),
        "{error}"
    );
    assert!(
        error.contains(&format!("5|{line}")),
        "the nearest line, numbered: {error}"
    );
    assert!(read(&folder, "strategy.md").contains("exact list"));
}

/// The nearest lines pasted back with their line numbers are refused with a plain reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_nearest_lines_pasted_back_with_their_numbers_are_refused_plainly() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("upsc-prep");
    std::fs::write(
        folder.join("strategy.md"),
        "# UPSC\n\n## Mains\n\nOne of the 8th Schedule languages.\n\nEnglish at matric standard.\n",
    )
    .unwrap();
    let chat = client.open(&folder).await;
    let miss = json!({"path": "strategy.md", "old_string": "One of the 8th Schedule tongues.", "new_string": "Any 8th Schedule language."});
    let pasted = json!({"path": "strategy.md", "old_string": "4|\n5|One of the 8th Schedule languages.", "new_string": "\nAny 8th Schedule language."});
    scripted(
        &mut client,
        &world,
        &chat,
        &[format!("edit {miss}"), format!("edit {pasted}")],
    )
    .await;
    let error = result_of(&world, &chat, 1).await.to_string();
    assert!(error.contains("line numbers"), "{error}");
    assert!(read(&folder, "strategy.md").contains("languages."));
}

/// A missed edit of a file changed since it was read says the file changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missed_edit_of_a_file_changed_since_its_read_says_so() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("draft");
    let page = "<script>\n    if (!reduced) requestAnimationFrame(frame);\n  }\n  let pauseT = 0, decidedThisPass = false;\n  proposeEdit();\n</script>\n";
    std::fs::write(folder.join("agents.html"), page).unwrap();
    let chat = client.open(&folder).await;
    let change = json!({"command": "sed -i.bak 's/pauseT = 0/pauseT = 0.9/' agents.html && rm agents.html.bak", "network": false});
    let edit = json!({
        "path": "agents.html",
        "old_string": "  let pauseT = 0, decidedThisPass = false;\n  proposeEdit();",
        "new_string": "  let pauseT = 0, decidedThisPass = false;\n  proposeEdit();\n  requestAnimationFrame(frame);",
    });
    scripted(
        &mut client,
        &world,
        &chat,
        &[
            format!("read {}", json!({"path": "agents.html"})),
            format!("shell_exec {change}"),
            format!("edit {edit}"),
        ],
    )
    .await;
    let error = result_of(&world, &chat, 2).await["payload"]["error"].to_string();
    assert!(
        error.contains("The file has changed since this chat last read it."),
        "{error}"
    );
    assert!(
        error.contains("4|  let pauseT = 0.9, decidedThisPass = false;"),
        "{error}"
    );
}

/// A resent edit that already landed reports done without writing again; a second write would add a rewind step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_sent_again_after_it_landed_reports_done_and_writes_nothing() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("notes");
    std::fs::write(folder.join("plan.md"), "Start 28 Sep 2026\n").unwrap();
    let chat = client.open(&folder).await;
    let edit = json!({"path": "plan.md", "old_string": "Start 28 Sep 2026", "new_string": "Start 4 Oct 2026"});
    scripted(
        &mut client,
        &world,
        &chat,
        &[format!("edit {edit}"), format!("edit {edit}")],
    )
    .await;
    let again = result_of(&world, &chat, 1).await;
    assert_eq!(again["status"], "ok", "{again}");
    assert!(
        again["payload"]["note"]
            .to_string()
            .contains("already made"),
        "{again}"
    );
    assert!(
        again["payload"].get("snapshot").is_none(),
        "nothing written: {again}"
    );
    assert_eq!(read(&folder, "plan.md"), "Start 4 Oct 2026\n");
}

/// A sub-agent transcript of local reads is not labelled as web content.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_only_sub_agent_transcript_does_not_mark_the_chat_as_web() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("inventory");
    std::fs::write(folder.join("notes.txt"), "local only\n").unwrap();
    let chat = client.open(&folder).await;
    let objective = format!("SCRIPT\nread {}", json!({"path": "notes.txt"}));
    let spawn = json!({"name": "inv", "objective": objective, "wait": true});
    let transcript = json!({"action": "transcript", "agent": "inv"});
    scripted(
        &mut client,
        &world,
        &chat,
        &[
            format!("agent_spawn {spawn}"),
            format!("agent {transcript}"),
        ],
    )
    .await;
    let events = logged(&world, &chat).await;
    let read_back = events
        .iter()
        .find(|event| {
            event.kind == kernel::EventKind::ToolObs
                && event.payload["payload"]["agent"] == "inv"
                && event.payload["payload"]["steps"].is_array()
        })
        .unwrap_or_else(|| panic!("no transcript result: {events:?}"));
    assert_ne!(
        read_back.trust,
        kernel::TrustLabel::Web,
        "a transcript of local reads is not web content: {:?}",
        read_back.payload
    );
}

/// A turn limit the model sends is ignored: a sub-agent gets the person's own steps setting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sub_agent_gets_the_persons_step_limit_whatever_the_model_asks() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("agent-steps");
    std::fs::write(folder.join("notes.txt"), "local only\n").unwrap();
    let chat = client.open(&folder).await;
    let read = json!({"path": "notes.txt"});
    let objective = format!("SCRIPT\nread {read}\nread {read}\nread {read}");
    let spawn = json!({"name": "steps", "objective": objective, "max_turns": 1, "wait": true});
    let raw = scripted(
        &mut client,
        &world,
        &chat,
        &[format!("agent_spawn {spawn}")],
    )
    .await;
    assert!(
        raw.contains(r#"\"status\":\"completed\""#) && !raw.contains("exhausted"),
        "the agent finishes its four steps despite the model's limit of one: {raw}"
    );
}

/// `replace_all` given beside `edits` applies to each edit that does not set its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replace_all_beside_an_edit_list_applies_to_each_edit_without_its_own() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("edit-all");
    std::fs::write(
        folder.join("dtypes.py"),
        "a = n.int\nb = n.int\nc = n.float\nd = n.float\n",
    )
    .unwrap();
    let chat = client.open(&folder).await;
    let call = json!({"path": "dtypes.py", "replace_all": true, "edits": [
        {"old_string": "n.int", "new_string": "int"},
        {"old_string": "c = n.float", "new_string": "c = float", "replace_all": false},
    ]});
    client.send(&chat, &format!("SCRIPT\nedit {call}")).await;
    let mut cards = Vec::new();
    loop {
        let (_, frame) = client
            .until(|frame| frame["method"] == "approval" || kind(frame, "turn.done"))
            .await;
        if frame["method"] != "approval" {
            break;
        }
        cards.push(
            frame["params"]["detail"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        );
        let gate = json!({"gate_id": frame["params"]["gate_id"], "approve": true});
        client.ask("approval.respond", Some(&chat), gate).await;
    }
    assert!(
        cards
            .iter()
            .any(|card| card.contains("+b = int") && card.contains("-b = n.int")),
        "the approval card shows the change it allows: {cards:?}"
    );
    assert_eq!(
        read(&folder, "dtypes.py"),
        "a = int\nb = int\nc = float\nd = n.float\n"
    );
}

/// The model is told how long each command ran, so it can see what a slow step costs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_result_tells_the_model_how_long_it_ran() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("timed")).await;
    let call = json!({"command": "echo timed", "network": false});
    let raw = scripted(&mut client, &world, &chat, &[format!("shell_exec {call}")]).await;
    // The prompt names wall time too, so take the mention that carries a number.
    let seconds = raw
        .split("wall time: ")
        .skip(1)
        .find_map(|rest| rest.split(" s").next()?.parse::<f64>().ok());
    assert!(
        raw.contains("timed") && seconds.is_some_and(|s| (0.0..60.0).contains(&s)),
        "the result names its run time: {raw}"
    );
}

/// In a chat a wait longer than 30 s is capped there and says only that, never a wait that did not happen.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shell_wait_past_the_chat_maximum_runs_at_the_maximum_and_says_so() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("long-wait")).await;
    let call = json!({"command": "echo done-at-once", "network": false, "timeout_s": 900});
    let raw = scripted(&mut client, &world, &chat, &[format!("shell_exec {call}")]).await;
    assert!(
        raw.contains("wait limit capped at 30 s"),
        "the cap was not named: {raw}"
    );
    assert!(
        !raw.contains("this waited"),
        "a command that finished at once was said to wait: {raw}"
    );
    assert!(!raw.contains("must be an integer"), "{raw}");
}

/// In a chat a long wait asked for still returns after 30 s, with the command running on in the background.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_wait_asked_in_a_chat_returns_after_30_seconds_and_the_command_runs_on() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("long-check");
    let chat = client.open(&folder).await;
    let call =
        json!({"command": "sleep 40; touch finished.txt", "network": false, "timeout_s": 600});
    let started = std::time::Instant::now();
    let raw = scripted(&mut client, &world, &chat, &[format!("shell_exec {call}")]).await;
    assert!(
        started.elapsed() < Duration::from_secs(38),
        "the call waited past 30 s: {:?}",
        started.elapsed()
    );
    assert!(
        raw.contains("keeps going in the background"),
        "it was not handed over: {raw}"
    );
    assert!(
        !folder.join("finished.txt").exists(),
        "the command ended before the call returned"
    );
    tokio::time::sleep(Duration::from_secs(15)).await;
    assert!(
        folder.join("finished.txt").exists(),
        "the command was stopped instead of running on"
    );
}

/// The requests a turn sent after its script ran, and how many carried the still-running reminder.
#[cfg(unix)]
async fn reminders_after(client: &mut Client, world: &World, chat: &str, call: Value) -> usize {
    client
        .send(chat, &format!("SCRIPT\nshell_exec {call}"))
        .await;
    loop {
        let (_, frame) = client
            .until(|frame| frame["method"] == "approval" || kind(frame, "turn.done"))
            .await;
        if frame["method"] != "approval" {
            break;
        }
        let gate = json!({"gate_id": frame["params"]["gate_id"], "approve": true});
        client.ask("approval.respond", Some(chat), gate).await;
    }
    std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .filter(|sent| last_user(sent).contains("Still running in the background"))
        .count()
}

/// A model that ends its turn while a command it waited on still runs is reminded once; one started
/// in the background on purpose is not.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ending_a_turn_while_a_handed_over_command_runs_reminds_the_model_once() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("handed-over")).await;
    let waited = json!({"command": "sleep 20", "network": false, "timeout_s": 1});
    assert_eq!(reminders_after(&mut client, &world, &chat, waited).await, 1);

    let other = client.open(&world.folder("on-purpose")).await;
    let server = json!({"command": "sleep 20", "network": false, "background": true});
    assert_eq!(
        reminders_after(&mut client, &world, &other, server).await,
        0
    );
}

/// The model is told a chat wait is at most 30 s and that a command running past it is not stopped,
/// and that one check on a task waits at most 300 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_model_is_told_the_wait_limits() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("limits")).await;
    client.send(&chat, "Hi").await;
    client.until(|frame| kind(frame, "turn.done")).await;
    let sent: Vec<Value> = std::iter::from_fn(|| world.provider.seen.try_recv().ok()).collect();
    let tools = sent[0]["tools"].as_array().unwrap();
    let schema = |part: &str| {
        tools
            .iter()
            .find(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .is_some_and(|name| name.contains(part))
            })
            .map(|tool| tool["function"]["parameters"].clone())
            .unwrap_or_else(|| panic!("no {part} tool: {tools:?}"))
    };
    let timeout = schema("exec")["properties"]["timeout_s"]["description"].to_string();
    assert!(
        timeout.contains("at most 30")
            && timeout.contains("not stopped")
            && timeout.contains("task.output"),
        "the wait is not explained: {timeout}"
    );
    assert_eq!(schema("output")["properties"]["wait_s"]["maximum"], 300);
}

/// A process a command leaves running outlives it and is named, even when its shell still holds the
/// command's output; one that keeps writing there ends once Medha stops reading.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_process_left_running_outlives_its_command_and_a_writer_into_its_output_does_not() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("leftovers");
    std::fs::create_dir_all(folder.join("site")).unwrap();
    let chat = client.open(&folder).await;
    let kept = json!({"command": "(sleep 1; touch kept.txt) >/dev/null 2>&1 &\necho started", "network": false});
    // The `cd &&` list runs in a background shell that keeps the command's output open.
    let served = json!({"command": "cd site && (sleep 4; touch ../served.txt) > server.log 2>&1 &\necho started", "network": false});
    let writer = json!({"command": "(while echo tick; do sleep 0.05; touch alive.txt; done) &\necho started", "network": false});
    let calls = [kept, served, writer].map(|call| format!("shell_exec {call}"));
    let raw = scripted(&mut client, &world, &chat, &calls).await;
    let messages: Value = serde_json::from_str(&raw).unwrap();
    let results: Vec<&str> = messages
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .collect();
    for result in &results[..2] {
        assert!(
            result.contains("still running") && result.contains("sleep"),
            "the process left running was not named: {result}"
        );
    }
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let _ = std::fs::remove_file(folder.join("alive.txt"));
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    assert!(
        folder.join("kept.txt").exists(),
        "a redirected process was stopped with its command"
    );
    assert!(
        folder.join("served.txt").exists(),
        "a process whose shell held the output was stopped with its command"
    );
    assert!(
        !folder.join("alive.txt").exists(),
        "a process writing into a closed output kept running"
    );
}

/// Each task's status, by id, as `task.output` lists them for the model.
#[cfg(unix)]
async fn task_statuses(client: &mut Client, world: &World, chat: &str) -> Value {
    let raw = scripted(client, world, chat, &["task_output {}".to_owned()]).await;
    let messages: Value = serde_json::from_str(&raw).unwrap();
    let listed: Value = messages
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .and_then(|m| m["content"].as_str())
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| panic!("no task list: {raw}"));
    listed["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|task| {
            (
                task["task_id"].as_str().unwrap_or_default().to_owned(),
                task["status"].clone(),
            )
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// A backend that stops in order stops every ordinary task, not just some, and leaves a kept one running.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backend_stop_ends_every_ordinary_task_and_keeps_a_kept_one() {
    let world = World::new();
    let folder = world.folder("restart");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    let task = |name: &str, keep: bool| json!({"command": format!("sleep 30; touch {name}"), "background": true, "keep_running": keep, "network": false});
    let starts = [task("a", false), task("b", false), task("c", true)]
        .map(|call| format!("shell_exec {call}"));
    scripted(&mut client, &world, &chat, &starts).await;
    drop(client);
    backend.stop_in_order();

    let backend = world.backend();
    let mut client = reopen(&backend, &folder, &chat).await;
    let statuses = task_statuses(&mut client, &world, &chat).await;
    assert_ne!(
        statuses["t1"], "running",
        "an ordinary task outlived a normal stop: {statuses}"
    );
    assert_ne!(
        statuses["t2"], "running",
        "an ordinary task outlived a normal stop: {statuses}"
    );
    assert_eq!(
        statuses["t3"], "running",
        "a kept task ended with a normal stop: {statuses}"
    );
    scripted(
        &mut client,
        &world,
        &chat,
        &[format!(
            "task_control {}",
            json!({"op": "kill", "task_id": "t3"})
        )],
    )
    .await;
}

/// A chat closed by its last viewer stops its ordinary tasks; one asked to keep running stays listed and stoppable.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kept_task_outlives_its_chat_closing_and_can_still_be_stopped() {
    let world = World::new();
    let folder = world.folder("kept");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let made = client
        .ask(
            "session.create",
            None,
            json!({"folder": folder, "ends_with_client": true}),
        )
        .await;
    let chat = made["result"]["session"]
        .as_str()
        .unwrap_or_else(|| panic!("{made}"))
        .to_owned();
    client
        .ask("session.attach", Some(&chat), json!({"after": 0}))
        .await;
    let kept = json!({"command": "sleep 30; touch kept", "background": true, "keep_running": true, "network": false});
    let plain = json!({"command": "sleep 30; touch plain", "background": true, "network": false});
    let told = scripted(
        &mut client,
        &world,
        &chat,
        &[format!("shell_exec {kept}"), format!("shell_exec {plain}")],
    )
    .await;
    assert!(
        told.contains("keeps running after this chat closes"),
        "the model was not told the task is kept: {told}"
    );
    drop(client);
    // The chat ends once its last viewer has gone; a busy machine takes longer to notice.
    let mut watcher = backend.connect().await;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while watcher.ask("session.list", None, json!({})).await["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|listed| listed["session"] == chat.as_str())
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the chat did not end once its last viewer left"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(watcher);

    let mut client = reopen(&backend, &folder, &chat).await;
    // A task found again is checked once a second, so its end shows within a few.
    let mut statuses = task_statuses(&mut client, &world, &chat).await;
    for _ in 0..5 {
        if statuses["t2"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        statuses = task_statuses(&mut client, &world, &chat).await;
    }
    assert_eq!(
        statuses["t1"], "running",
        "the kept task ended with its chat: {statuses}"
    );
    assert_ne!(
        statuses["t2"], "running",
        "an ordinary task outlived its chat: {statuses}"
    );
    scripted(
        &mut client,
        &world,
        &chat,
        &[format!(
            "task_control {}",
            json!({"op": "kill", "task_id": "t1"})
        )],
    )
    .await;
    // A task found again is checked once a second, so its end shows within a few.
    let mut statuses = task_statuses(&mut client, &world, &chat).await;
    for _ in 0..5 {
        if statuses["t1"] != "running" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        statuses = task_statuses(&mut client, &world, &chat).await;
    }
    assert_ne!(
        statuses["t1"], "running",
        "the kept task could not be stopped later: {statuses}"
    );
}

/// A chat model with no reply limit set is sent the default cap, lowered to what its window has left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_model_with_no_reply_limit_set_is_sent_the_default_cap_within_its_window() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("reply-cap");
    let chat = client.open(&folder).await;
    first_message(&mut client, &chat).await;
    // The test server reports a 128,000-token window, room for the whole default.
    let sent = last_sent(&world);
    assert_eq!(
        sent["max_tokens"], 32_000,
        "the default reply cap was not sent: {}",
        sent["max_tokens"]
    );

    let profile = json!({"protocol": "open-ai-chat", "base_url": world.provider.url,
        "model": "test-model", "auth": "none", "max_ctx": 32768});
    let save = json!({"method": "settings.model.save",
        "params": {"name": "small", "profile": profile, "default": true}});
    client.about(&folder, save).await.expect("a model is saved");
    let small = client.open(&folder).await;
    first_message(&mut client, &small).await;
    let cap = last_sent(&world)["max_tokens"]
        .as_u64()
        .unwrap_or_else(|| panic!("no reply cap was sent"));
    // Less than the default by at least the prompt and a margin, more than a fixed share of the window.
    assert!(
        cap > 32_768 / 4 && cap <= 32_768 - 4_096,
        "the reply cap was not what the window has left: {cap}"
    );
}

/// A chat model whose own reply limit the catalogue knows is sent that limit, not the fallback.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_model_is_sent_its_own_reply_limit_when_the_catalogue_knows_it() {
    let world = World::new();
    std::fs::create_dir_all(world.home()).unwrap();
    let fetched = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let snapshot = json!({"schema_version": 4, "fetched_at_unix": fetched,
        "entries": {"test-model": {"context": 128000, "output": 64000}}});
    std::fs::write(
        world.home().join("models_dev_cache.json"),
        snapshot.to_string(),
    )
    .unwrap();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("own-limit")).await;
    first_message(&mut client, &chat).await;
    let sent = last_sent(&world);
    assert_eq!(
        sent["max_tokens"], 64_000,
        "the model's own reply limit was not sent: {}",
        sent["max_tokens"]
    );
}

/// A command's result names it by its first line, so a long command is not sent back to the model twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_command_comes_back_named_by_its_first_line_not_in_full() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("long-command")).await;
    let body = "body-line-only-the-call-carries";
    let command = format!("cat > note.txt <<'EOF'\n{body}\nEOF\necho written");
    let call = json!({"command": command, "network": false});
    let raw = scripted(&mut client, &world, &chat, &[format!("shell_exec {call}")]).await;
    let messages: Value = serde_json::from_str(&raw).unwrap();
    let result = messages
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .and_then(|m| m["content"].as_str())
        .unwrap_or_else(|| panic!("no tool result: {raw}"));
    assert!(
        result.starts_with("$ cat > note.txt <<'EOF'"),
        "the result did not name its command: {result}"
    );
    assert!(
        result.contains("written"),
        "the command did not run: {result}"
    );
    assert!(
        !result.contains(body),
        "the command's body was sent back in its result: {result}"
    );
}

/// A plan step in a state the plan cannot show is refused with the states it can, never stored as another state.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plan_step_in_an_unknown_state_is_refused_not_rewritten() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("plan-states")).await;
    let plan = json!({"steps": [{"title": "build", "status": "completed"}, {"title": "deploy", "status": "blocked"}]});
    let raw = scripted(&mut client, &world, &chat, &[format!("update_plan {plan}")]).await;
    assert!(
        raw.contains("pending, in_progress or completed"),
        "the allowed states were not named: {raw}"
    );
    assert!(
        !raw.contains(r#"\"status\":\"pending\""#),
        "the blocked step was stored as pending: {raw}"
    );
}

/// The tool descriptions the model receives match what each tool does and the prompt's checking rule.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tool_descriptions_match_what_the_tools_do() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("descriptions")).await;
    first_message(&mut client, &chat).await;
    let sent = last_sent(&world);
    let described = |name: &str| {
        sent["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|tool| tool["function"]["name"] == name)
            .and_then(|tool| tool["function"]["description"].as_str())
            .unwrap_or_else(|| panic!("no {name} tool was offered"))
            .to_owned()
    };
    let control = described("task_control");
    for op in ["kill", "remove", "write", "submit", "close"] {
        assert!(
            control.contains(&format!("\"{op}\"")),
            "task.control does not describe `{op}`: {control}"
        );
    }
    let spawn = described("agent_spawn");
    assert!(
        spawn.contains("unless `fork`"),
        "a forked child does see the conversation: {spawn}"
    );
    let diagnostics = described("diagnostics");
    assert!(
        !diagnostics.contains("before calling it done"),
        "conflicts with the smallest-check rule: {diagnostics}"
    );
}

/// A call to a misnamed shell tool is told which offered tool to use.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_misnamed_shell_call_is_pointed_at_the_shell_tool() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("misnamed")).await;
    let call = json!({"command": "echo hi", "network": false});
    let raw = scripted(
        &mut client,
        &world,
        &chat,
        &[format!("shell_command {call}")],
    )
    .await;
    assert!(raw.contains("Use `shell_exec`"), "{raw}");
}

/// A field the tool does not have is named in the result with the fields it does have.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_field_a_tool_does_not_have_is_named_with_the_one_it_meant() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("unknown-field")).await;
    let raw = scripted(
        &mut client,
        &world,
        &chat,
        &[format!("task_output {}", json!({"timeout_s": 5}))],
    )
    .await;
    assert!(
        raw.contains("`timeout_s` is not a field of task.output") && raw.contains("`wait_s`"),
        "{raw}"
    );
}

/// Code assigning an expression to a variable named `key` is read and edited as written, not redacted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn code_with_a_variable_named_key_is_read_and_edited_as_written() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("code-key");
    let code = "API_KEY = 'Zq81-vK2mPx9wLr7Tn'\n\n\ndef resolve(name):\n    key = name.upper()\n    return key\n\n\ndef pair_of(name):\n    pair = name.upper()\n    return pair\n";
    std::fs::write(folder.join("client.py"), code).unwrap();
    let chat = client.open(&folder).await;
    let edit = json!({"path": "client.py", "edits": [
        {"old_string": "    pair = name.upper()\n", "new_string": "    pair = name.upper().strip()\n"}]});
    let raw = scripted(
        &mut client,
        &world,
        &chat,
        &[
            format!("read {}", json!({"path": "client.py"})),
            format!("edit {edit}"),
        ],
    )
    .await;
    assert!(
        raw.contains("key = name.upper()") && raw.contains("pair = name.upper()"),
        "{raw}"
    );
    assert!(
        !raw.contains("Zq81-vK2mPx9wLr7Tn"),
        "a real key is still removed: {raw}"
    );
    assert!(read(&folder, "client.py").contains("pair = name.upper().strip()"));
}

/// An agent is continued only when the call says `continue`; a start that also names an agent still starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_is_continued_by_asking_for_it_and_never_by_a_stray_field() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("agents")).await;
    let first = json!({"name": "inv", "objective": "first job", "wait": true});
    let more = json!({"action": "continue", "agent": "inv", "text": "second job"});
    let other = json!({"name": "other", "objective": "third job", "agent": "inv", "wait": true});
    let raw = scripted(
        &mut client,
        &world,
        &chat,
        &[
            format!("agent_spawn {first}"),
            format!("agent_spawn {more}"),
            format!("agent_spawn {other}"),
        ],
    )
    .await;
    assert!(
        raw.contains("Picked up where it left off"),
        "continue reaches the agent: {raw}"
    );
    assert!(
        raw.contains(r#"\"agent\":\"/other\""#),
        "a start naming an agent still starts: {raw}"
    );
}

/// A continued agent receives only the follow-up, not its first brief again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_continued_agent_receives_only_the_follow_up() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("agent-follow-up")).await;
    let first = json!({"name": "inv", "objective": "first job", "wait": true});
    let more = json!({"action": "continue", "agent": "inv", "text": "second job", "wait": true});
    client
        .send(
            &chat,
            &format!("SCRIPT\nagent_spawn {first}\nagent_spawn {more}"),
        )
        .await;
    loop {
        let (_, frame) = client
            .until(|frame| frame["method"] == "approval" || kind(frame, "turn.done"))
            .await;
        if frame["method"] != "approval" {
            break;
        }
        let gate = json!({"gate_id": frame["params"]["gate_id"], "approve": true});
        client.ask("approval.respond", Some(&chat), gate).await;
    }
    // A continued agent runs on in the background, so its request may come after the turn ends.
    let mut last_asks = Vec::new();
    while !last_asks.iter().any(|text| text == "second job") {
        let Ok(body) = world.provider.seen.recv_timeout(Duration::from_secs(30)) else {
            break;
        };
        let Some(last) = body["messages"]
            .as_array()
            .and_then(|all| all.last())
            .cloned()
        else {
            continue;
        };
        let content = &last["content"];
        let text = content
            .as_str()
            .or_else(|| content[0]["text"].as_str())
            .unwrap_or_default()
            .to_owned();
        if last["role"] == "user" && !text.starts_with("SCRIPT") {
            last_asks.push(text);
        }
    }
    assert!(
        last_asks
            .iter()
            .any(|text| text.contains("first job") && text.contains("focused sub-agent")),
        "the first brief carries the agent's setup: {last_asks:?}"
    );
    assert!(
        last_asks.iter().any(|text| text == "second job"),
        "the follow-up arrives as itself: {last_asks:?}"
    );
}

/// A `medha.lock` broken mid-chat keeps the settings already in force and says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lock_broken_mid_chat_keeps_its_settings_and_says_so() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("broken-lock");
    std::fs::write(folder.join("notes.txt"), "kept\n").unwrap();
    std::fs::write(
        folder.join("medha.lock"),
        "[policy]\napprove = [\"read\"]\n",
    )
    .unwrap();
    let chat = client.open(&folder).await;
    let (asked, _) = read_watching(&mut client, &chat).await;
    assert!(asked, "the lock makes a read ask first");
    std::fs::write(folder.join("medha.lock"), "[policy\napprove = [\"read\"]\n").unwrap();
    let (asked, told) = read_watching(&mut client, &chat).await;
    assert!(asked, "a broken lock does not drop the rule in force");
    assert!(told, "the person is told the lock is broken");
}

/// Runs one scripted read, approving what it asks; whether it asked, and whether a lock notice was shown.
async fn read_watching(client: &mut Client, chat: &str) -> (bool, bool) {
    let read = json!({"path": "notes.txt"});
    client.send(chat, &format!("SCRIPT\nread {read}")).await;
    let (mut asked, mut told) = (false, false);
    loop {
        let (_, frame) = client.event().await;
        told |= frame.to_string().contains("medha.lock could not be read");
        if frame["method"] == "approval" {
            asked = true;
            let gate = json!({"gate_id": frame["params"]["gate_id"], "approve": true});
            client.ask("approval.respond", Some(chat), gate).await;
        }
        if kind(&frame, "turn.done") {
            return (asked, told);
        }
    }
}

/// A rewound branch, and reopening it later, keep what every other chat in the project saved to memory.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rewound_branch_keeps_the_projects_shared_memory() {
    let world = World::new();
    let folder = world.folder("shared-memory");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let saver = client.open(&folder).await;
    let fact = json!({"op": "write", "name": "deploy-target", "claim": "Deploys go to alpha-cluster-7.",
        "description": "Deploys go to alpha-cluster-7", "kind": "project"});
    scripted(&mut client, &world, &saver, &[format!("memory {fact}")]).await;
    let written = result_of(&world, &saver, 0).await;
    assert_eq!(written["status"], "ok", "the memory is saved: {written}");
    let seen = |world: &World| {
        std::iter::from_fn(|| world.provider.seen.try_recv().ok())
            .last()
            .unwrap()["messages"]
            .to_string()
    };
    let chat = client.open(&folder).await;
    first_message(&mut client, &chat).await;
    assert!(
        seen(&world).contains("alpha-cluster-7"),
        "another chat's memory reaches this one"
    );
    let points = client
        .ask("session.rewind.points", Some(&chat), json!({}))
        .await;
    let at = points["result"]["points"][0]["id"].clone();
    let rewound = client
        .ask(
            "session.rewind",
            Some(&chat),
            json!({"at": at, "scope": "conversation"}),
        )
        .await;
    let branch = rewound["result"]["session"].as_str().unwrap().to_string();
    // The live chat keeps its key; the rewind switched it onto the branch.
    first_message(&mut client, &chat).await;
    assert!(
        seen(&world).contains("alpha-cluster-7"),
        "the rewind kept the project's memory"
    );
    drop(client);
    drop(backend);
    let backend = world.backend();
    let mut client = reopen(&backend, &folder, &branch).await;
    first_message(&mut client, &branch).await;
    assert!(
        seen(&world).contains("alpha-cluster-7"),
        "reopening the branch kept the project's memory"
    );
}

/// A fact about who the user is saves and reaches the next chat; a wrong kind's refusal names the right ones.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_memory_about_the_user_is_saved_and_a_wrong_kind_names_the_right_ones() {
    let world = World::new();
    let folder = world.folder("about-user");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let saver = client.open(&folder).await;
    let fact = json!({"op": "write", "name": "user-role", "claim": "The user is a platform engineer.",
        "description": "The user is a platform engineer", "kind": "user", "scope": "user"});
    let wrong = json!({"op": "write", "name": "user-team", "claim": "The user works on payments.",
        "description": "The user's team", "kind": "person"});
    scripted(
        &mut client,
        &world,
        &saver,
        &[format!("memory {fact}"), format!("memory {wrong}")],
    )
    .await;
    let written = result_of(&world, &saver, 0).await;
    assert_eq!(
        written["status"], "ok",
        "a fact about the user is saved: {written}"
    );
    let refused = result_of(&world, &saver, 1).await.to_string();
    assert!(
        [
            "preference",
            "project",
            "feedback",
            "reference",
            "decision",
            "user"
        ]
        .iter()
        .all(|kind| refused.contains(kind)),
        "the refusal names the kinds to choose from: {refused}"
    );
    let chat = client.open(&folder).await;
    first_message(&mut client, &chat).await;
    let sent = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .last()
        .unwrap()["messages"]
        .to_string();
    assert!(
        sent.contains("platform engineer"),
        "the next chat recalls who the user is"
    );
}

/// A memory another chat is saving while this one opens is in this chat's recall, never erased by it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_memory_saved_while_a_chat_opens_reaches_that_chat() {
    let world = World::new();
    let folder = world.folder("memory-race");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let saver = client.open(&folder).await;
    first_message(&mut client, &saver).await;
    let state = std::fs::read_dir(world.home().join("projects"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.join("events.db").is_file())
        .unwrap();
    let log = store::SqliteLog::open_with_mutation_lock(
        state.join("events.db"),
        world.home().join("mutations.db"),
    )
    .unwrap();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let entry = memory::MemoryEntry {
        name: "release-day".into(),
        claim: "Releases ship on Thursdays.".into(),
        description: "Releases ship on Thursdays".into(),
        kind: memory::MemoryKind::Project,
        scope: memory::Scope::Project,
        trust: kernel::TrustLabel::User,
        confidence: memory::ConfidenceRung::UserStated,
        provenance: Vec::new(),
        sessions: Vec::new(),
        version: 1,
        pinned: false,
        links: Vec::new(),
        created: now,
        updated: now,
    };
    let op = serde_json::to_value(memory::MemoryOp::Write { entry }).unwrap();
    let mut session = kernel::Session::new();
    session.id = saver.parse().unwrap();

    let mut window = backend.connect().await;
    let chat = {
        // Held as a chat holds it from its memory write until the write is logged.
        let lease = log
            .acquire_mutation_lease("memory:project:release-day")
            .await
            .unwrap();
        let opening = window.open(&folder);
        tokio::pin!(opening);
        let early = tokio::select! {
            chat = &mut opening => Some(chat),
            _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => None,
        };
        log.append(kernel::Event::memory_write(&session, op))
            .await
            .unwrap();
        drop(lease);
        match early {
            Some(chat) => chat,
            None => opening.await,
        }
    };
    first_message(&mut window, &chat).await;
    let sent = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .last()
        .unwrap()["messages"]
        .to_string();
    assert!(
        sent.contains("Releases ship on Thursdays"),
        "the chat opened without the memory saved meanwhile"
    );
}

/// A misspelled limit stops the chat with the key named; another unknown key opens it with a notice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_misspelled_setting_is_named_and_a_misspelled_limit_stops_the_chat() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;

    let limited = world.folder("typo-limit");
    std::fs::write(limited.join("medha.lock"), "[budget]\nmax_toknes = 1\n").unwrap();
    let refused = client.create(&limited, None).await;
    assert!(
        refused["result"]["session"].is_null()
            && refused["error"].to_string().contains("max_toknes"),
        "a misspelled limit opened a chat with no limit: {refused}"
    );

    let other = world.folder("typo-other");
    std::fs::write(other.join("medha.lock"), "[memory]\nenabeld = false\n").unwrap();
    let made = client.create(&other, None).await;
    assert!(
        made["result"]["session"].is_string(),
        "an unknown key outside a limit blocked the chat: {made}"
    );
    assert!(
        made["result"]["about"]["notices"]
            .to_string()
            .contains("memory.enabeld"),
        "the unknown key was not named: {made}"
    );
}

/// The memory index points the model only at tools this chat was given.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_memory_index_names_only_tools_the_chat_has() {
    let world = World::new();
    let folder = world.folder("recall-tools");
    std::fs::write(
        folder.join("medha.lock"),
        "[tools]\ndeny = [\"sessions.search\"]\n",
    )
    .unwrap();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let saver = client.open(&folder).await;
    let fact = json!({"op": "write", "name": "deploy-target", "claim": "Deploys go to the staging cluster.",
        "description": "Deploys go to staging", "kind": "project"});
    scripted(&mut client, &world, &saver, &[format!("memory {fact}")]).await;
    assert_eq!(result_of(&world, &saver, 0).await["status"], "ok");

    let chat = client.open(&folder).await;
    first_message(&mut client, &chat).await;
    let sent = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .last()
        .unwrap();
    let system = sent["messages"][0]["content"].as_str().unwrap_or_default();
    let footer = system
        .lines()
        .find(|line| line.starts_with("…full entries"))
        .unwrap_or_else(|| panic!("no memory index footer: {system}"));
    let tools = super::offered(&sent);
    assert!(tools.contains(&"memory".to_string()), "{tools:?}");
    assert!(
        footer.contains("memory") && !footer.contains("memory.search"),
        "the footer names a tool the chat lacks: {footer}"
    );
    assert!(
        !footer.contains("sessions.search"),
        "the footer names a switched-off tool: {footer}"
    );
}

/// A reply streamed in thousands of tiny pieces, as a fast model sends it, never ends the chat it belongs to.
#[tokio::test]
async fn a_reply_streamed_in_thousands_of_pieces_keeps_the_chat_alive() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("burst")).await;
    client.send(&chat, "BURST 6000").await;
    // The app reads nothing while the reply streams, as a busy one does.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let mut text = String::new();
    let end = loop {
        let (_, frame) = client.event().await;
        if kind(&frame, "model.text") {
            text.push_str(frame["params"]["delta"].as_str().unwrap());
        }
        if kind(&frame, "turn.done") || frame["method"] == "session.ended" {
            break frame;
        }
    };
    assert_ne!(
        end["method"], "session.ended",
        "the chat ended mid-reply: {end}"
    );
    let streamed: String = (0..6000).map(|i| format!("{i} ")).collect();
    assert_eq!(text, streamed, "the reply did not arrive whole");
    client.send(&chat, "Hi").await;
    client.until(|frame| kind(frame, "turn.done")).await;
}

/// Waiting longer than a minute on a background command returns its end, never a tool timeout.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_longer_than_a_minute_on_a_background_command_returns_its_end() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("long-wait")).await;
    let start =
        json!({"command": "sleep 65; echo slow-work-done", "network": false, "background": true});
    let wait = json!({"task_id": "t1", "wait_s": 90});
    client
        .send(
            &chat,
            &format!("SCRIPT\nshell_exec {start}\ntask_output {wait}"),
        )
        .await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let gate = json!({"gate_id": approval["params"]["gate_id"], "approve": true});
    client.ask("approval.respond", Some(&chat), gate).await;
    // The wait itself is quiet for over a minute, longer than the client's usual patience.
    loop {
        let frame = match client.events.pop_front() {
            Some(frame) => frame,
            None => tokio::time::timeout(
                Duration::from_secs(150),
                wire::read_frame(&mut client.reader),
            )
            .await
            .expect("the backend went quiet during the wait")
            .expect("the backend closed the connection"),
        };
        if frame["method"] == "session.event" && kind(&frame["params"]["frame"], "turn.done") {
            break;
        }
    }
    let waited = result_of(&world, &chat, 1).await.to_string();
    assert!(
        !waited.contains("timed out after"),
        "the wait failed as a timeout: {waited}"
    );
    assert!(
        waited.contains("slow-work-done"),
        "the wait did not return the command's end: {waited}"
    );
}

/// A background command's output too long to hold is named in full, and the model can read the part left out.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_whole_of_a_long_background_output_is_named_and_readable() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("long-output");
    // Its end must not start a turn of its own: a message sent meanwhile would steer that turn, not run.
    std::fs::write(
        folder.join("medha.lock"),
        "[budget]\nbackground_wakes = 0\n",
    )
    .unwrap();
    let chat = client.open(&folder).await;
    let start = json!({"command": "seq 1 3000000", "network": false, "background": true});
    // A line never printed: the wait lasts until the command has printed everything and ended.
    let wait = json!({"task_id": "t1", "wait_s": 60, "until": "never-printed"});
    client
        .send(
            &chat,
            &format!("SCRIPT\nshell_exec {start}\ntask_output {wait}"),
        )
        .await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let gate = json!({"gate_id": approval["params"]["gate_id"], "approve": true});
    client.ask("approval.respond", Some(&chat), gate).await;
    client.until(|frame| kind(frame, "turn.done")).await;

    let waited = result_of(&world, &chat, 1).await;
    let file = waited["payload"]["full_output"]["stdout"]
        .as_str()
        .unwrap_or_else(|| panic!("the full output was not named: {waited}"))
        .to_owned();
    let middle = json!({"path": file, "offset": 1_500_000});
    client.send(&chat, &format!("SCRIPT\nread {middle}")).await;
    client.until(|frame| kind(frame, "turn.done")).await;
    let read = result_of(&world, &chat, 2).await.to_string();
    assert!(
        read.contains("1500000"),
        "the part left out could not be read: {read}"
    );
}

/// A wait that ends while its command runs says so, and a new message ends a long wait at once.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_says_its_command_still_runs_and_a_new_message_ends_it() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("wait-release")).await;
    let start = json!({"command": "sleep 120", "network": false, "background": true});
    let short = json!({"task_id": "t1", "wait_s": 1});
    let long = json!({"task_id": "t1", "wait_s": 120});
    client
        .send(
            &chat,
            &format!("SCRIPT\nshell_exec {start}\ntask_output {short}\ntask_output {long}"),
        )
        .await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let gate = json!({"gate_id": approval["params"]["gate_id"], "approve": true});
    client.ask("approval.respond", Some(&chat), gate).await;
    for _ in 0..2 {
        client.until(|frame| kind(frame, "tool.observation")).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let steer = json!({"content": "what is happening?", "intent": {"kind": "steer", "turn": 1}});
    let steered = std::time::Instant::now();
    client.ask("message.send", Some(&chat), steer).await;
    client.until(|frame| kind(frame, "turn.done")).await;
    assert!(
        steered.elapsed() < Duration::from_secs(60),
        "the wait ran out its time though a message arrived"
    );

    let timed_out = result_of(&world, &chat, 1).await.to_string();
    assert!(
        timed_out.contains("still running") && timed_out.contains("not an error"),
        "a wait that ended mid-run did not say so: {timed_out}"
    );
    let released = result_of(&world, &chat, 2).await.to_string();
    assert!(
        released.contains("new message") && released.contains("still running"),
        "the released wait did not say why: {released}"
    );
    let sent: Vec<Value> = std::iter::from_fn(|| world.provider.seen.try_recv().ok()).collect();
    let tools = sent[0]["tools"].to_string();
    assert!(
        tools.contains("Do not pipe into head or tail or silence errors"),
        "the model is not told to keep output whole: {tools}"
    );
}

/// A command-access card asks one plain question and sends the command and each folder as their own parts.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_access_card_asks_a_plain_question_with_its_parts() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("project");
    let elsewhere = world.folder("elsewhere");
    let chat = client.open(&folder).await;
    let list =
        json!({"command": "ls", "network": false, "workdir": elsewhere, "read_paths": [elsewhere]});
    client
        .send(&chat, &format!("SCRIPT\nshell_exec {list}"))
        .await;
    let (_, frame) = client.until(|frame| frame["method"] == "approval").await;
    let card = &frame["params"];
    assert_eq!(card["kind"], "access", "{card}");
    assert_eq!(
        card["action"], "Let this command reach one more folder?",
        "{card}"
    );
    let parts = &card["access"];
    assert_eq!(parts["command"], "ls", "{card}");
    assert!(
        parts["workdir"].as_str().is_some_and(|dir| !dir.is_empty()),
        "{card}"
    );
    assert_eq!(parts["read"].as_array().map(Vec::len), Some(1), "{card}");
    assert_eq!(parts["outside_sandbox"], false, "{card}");
    let gate = json!({"gate_id": card["gate_id"], "approve": false});
    client.ask("approval.respond", Some(&chat), gate).await;
    client.until(|frame| kind(frame, "turn.done")).await;
}

/// A write refused to a relative path names the folder it was refused in, never the shell that reported it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_relative_write_names_its_folder_not_the_shell() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("project");
    let elsewhere = world.folder("elsewhere");
    let chat = client.open(&folder).await;
    let write = json!({"command": "echo x > made.txt", "network": false,
        "workdir": elsewhere, "read_paths": [elsewhere]});
    scripted(&mut client, &world, &chat, &[format!("shell_exec {write}")]).await;
    let refused = result_of(&world, &chat, 0).await;
    assert!(
        !elsewhere.join("made.txt").exists(),
        "the write was not refused, so nothing was tested: {refused}"
    );
    assert_eq!(
        refused["payload"]["denied_paths"],
        json!([elsewhere]),
        "the refusal named the wrong folder: {refused}"
    );
}

/// A refusal whose message names no full path, as `mkdir` prints it, still names the folder the command ran in.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_naming_no_full_path_names_the_folder_the_command_ran_in() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("project");
    let elsewhere = world.folder("elsewhere");
    let chat = client.open(&folder).await;
    let make = json!({"command": "mkdir newdir", "network": false,
        "workdir": elsewhere, "read_paths": [elsewhere]});
    scripted(&mut client, &world, &chat, &[format!("shell_exec {make}")]).await;
    let refused = result_of(&world, &chat, 0).await;
    assert!(
        !elsewhere.join("newdir").exists(),
        "the folder was made, so nothing was tested: {refused}"
    );
    assert_eq!(
        refused["payload"]["denied_paths"],
        json!([elsewhere]),
        "the refusal named the wrong folder: {refused}"
    );
}

/// A copy to ~/Desktop fails where ~ is the sandbox's own home, and names the user's real Desktop to use instead.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_to_the_private_homes_desktop_fails_and_names_the_users_own() {
    let world = World::new();
    let os_home = world.folder("os-home");
    let backend = world.backend_in(&[("HOME", os_home.to_str().unwrap())]);
    let mut client = backend.connect().await;
    let folder = world.folder("project");
    std::fs::write(folder.join("video.mp4"), "frames").unwrap();
    let chat = client.open(&folder).await;
    let copy = json!({"command": "mkdir -p ~/Desktop/campaign && cp video.mp4 ~/Desktop/campaign/",
        "network": false});
    scripted(&mut client, &world, &chat, &[format!("shell_exec {copy}")]).await;
    let refused = result_of(&world, &chat, 0).await;
    assert_ne!(
        refused["payload"]["exit_code"],
        json!(0),
        "the copy succeeded where the user never sees it: {refused}"
    );
    let real = os_home.join("Desktop").display().to_string();
    assert!(
        refused["payload"]["sandbox_blocked"]
            .as_str()
            .is_some_and(|note| note.contains(&real)),
        "the note did not name the user's own Desktop: {refused}"
    );
    assert!(
        refused["payload"].get("denied_paths").is_none(),
        "the sandbox's own folder was offered for approval: {refused}"
    );
}

/// A refusal whose error names no path, as uutils' mkdir prints it, still names the user's own Desktop from the command.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pathless_refusal_still_names_the_users_own_desktop_from_the_command() {
    let world = World::new();
    let os_home = world.folder("os-home");
    let backend = world.backend_in(&[("HOME", os_home.to_str().unwrap())]);
    let mut client = backend.connect().await;
    let folder = world.folder("project");
    let chat = client.open(&folder).await;
    let copy = json!({"command": "mkdir -p ~/Desktop/campaign 2>/dev/null || { echo 'mkdir: Permission denied' >&2; exit 1; }",
        "network": false});
    scripted(&mut client, &world, &chat, &[format!("shell_exec {copy}")]).await;
    let refused = result_of(&world, &chat, 0).await;
    let real = os_home.join("Desktop").display().to_string();
    assert!(
        refused["payload"]["sandbox_blocked"]
            .as_str()
            .is_some_and(|note| note.contains(&real)),
        "the note did not name the user's own Desktop: {refused}"
    );
}

/// A command that changes folder itself names no refused folder, and is told to use workdir so the next refusal can.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_after_cd_names_no_folder_and_asks_for_workdir() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("project");
    let elsewhere = world.folder("elsewhere");
    let chat = client.open(&folder).await;
    let command = format!("cd {} && echo x > made.txt", elsewhere.display());
    let write = json!({"command": command, "network": false, "read_paths": [elsewhere]});
    scripted(&mut client, &world, &chat, &[format!("shell_exec {write}")]).await;
    let refused = result_of(&world, &chat, 0).await;
    assert!(
        !elsewhere.join("made.txt").exists(),
        "the write was not refused, so nothing was tested: {refused}"
    );
    assert!(
        refused["payload"].get("denied_paths").is_none(),
        "a folder was named without proof: {refused}"
    );
    assert!(
        refused["payload"]["sandbox_blocked"]
            .as_str()
            .is_some_and(|note| note.contains("workdir")),
        "the note did not point to workdir: {refused}"
    );
}

/// The newest request the model was sent.
fn last_sent(world: &World) -> Value {
    let sent: Vec<Value> = std::iter::from_fn(|| world.provider.seen.try_recv().ok()).collect();
    sent.last().expect("the model was sent nothing").clone()
}

/// The scratch folder named in a request's first user message.
fn scratch_in(body: &Value) -> String {
    let first = body["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|message| message["role"] == "user"))
        .unwrap_or_else(|| panic!("no user message: {body}"));
    let text = match &first["content"] {
        Value::String(text) => text.clone(),
        parts => parts
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str())
            .collect(),
    };
    let (_, rest) = text
        .split_once("Scratch folder: ")
        .unwrap_or_else(|| panic!("no scratch folder before the first message: {text}"));
    rest.lines().next().unwrap_or_default().to_owned()
}

/// The scratch folder the model was last shown, read from what it was sent.
fn scratch_shown(world: &World) -> String {
    scratch_in(&last_sent(world))
}

/// Send `text`, approve every card, and return each request the model was sent for it.
async fn sent_for(client: &mut Client, world: &World, chat: &str, text: &str) -> Vec<Value> {
    client.send(chat, text).await;
    loop {
        let (_, frame) = client
            .until(|frame| frame["method"] == "approval" || kind(frame, "turn.done"))
            .await;
        if frame["method"] != "approval" {
            break;
        }
        let gate = json!({"gate_id": frame["params"]["gate_id"], "approve": true});
        client.ask("approval.respond", Some(chat), gate).await;
    }
    std::iter::from_fn(|| world.provider.seen.try_recv().ok()).collect()
}

/// The assistant turn that called a tool in `body`, as it was sent back.
fn calling_turn(body: &Value) -> Value {
    body["messages"]
        .as_array()
        .and_then(|messages| {
            messages
                .iter()
                .find(|m| m["role"] == "assistant" && m.get("tool_calls").is_some())
        })
        .cloned()
        .unwrap_or_else(|| panic!("no assistant tool call was sent back: {body}"))
}

/// A model the catalogue does not know still gets its thinking back after a tool call, so it need not think it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unlisted_models_thinking_goes_back_with_the_request_after_its_tool_call() {
    let world = World::new();
    let folder = world.folder("project");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    let sent = sent_for(
        &mut client,
        &world,
        &chat,
        "THINK compare the totals `echo ran`",
    )
    .await;
    let turn = calling_turn(sent.last().expect("no request after the tool call"));
    assert_eq!(
        turn["reasoning_content"], "plan: compare the totals `echo ran`",
        "{turn}"
    );
}

/// A server that refuses both thinking fields, one per refusal, gets each left out in turn and neither again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_refuses_the_thinking_field_is_sent_none_from_then_on() {
    let world = World::new();
    let folder = world.folder("project");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    let first = sent_for(&mut client, &world, &chat, "THINK STRICT_SERVER `echo ran`").await;
    assert_eq!(
        first.len(),
        4,
        "expected: the call, the refused follow-up, two retries: {first:?}"
    );
    assert!(
        calling_turn(&first[1]).get("reasoning_content").is_some(),
        "the thinking was never offered"
    );
    let retried = calling_turn(&first[3]);
    assert!(
        retried.get("reasoning_content").is_none() && retried.get("reasoning").is_none(),
        "{retried}"
    );
    let next = sent_for(&mut client, &world, &chat, "STRICT_SERVER again").await;
    assert_eq!(next.len(), 1, "a refused field was tried again: {next:?}");
}

/// A server that refuses only `reasoning`, worded "Unsupported parameter", keeps getting `reasoning_content`,
/// the reasoning setting is left alone, and the refusal outlives a restart.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_thinking_field_goes_and_the_one_the_server_reads_stays() {
    let world = World::new();
    let folder = world.folder("project");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    let first = sent_for(&mut client, &world, &chat, "THINK PICKY_SERVER `echo ran`").await;
    assert_eq!(
        first.len(),
        3,
        "expected: the call, the refused follow-up, one retry: {first:?}"
    );
    assert_eq!(
        first[1].get("reasoning_effort"),
        first[2].get("reasoning_effort"),
        "the reasoning setting changed"
    );
    let retried = calling_turn(&first[2]);
    assert_eq!(
        retried["reasoning_content"], "plan: PICKY_SERVER `echo ran`",
        "{retried}"
    );
    assert!(retried.get("reasoning").is_none(), "{retried}");
    drop(client);
    drop(backend);

    let backend = world.backend();
    let mut client = reopen(&backend, &folder, &chat).await;
    let next = sent_for(&mut client, &world, &chat, "PICKY_SERVER again").await;
    assert_eq!(
        next.len(),
        1,
        "the refused field was sent again after a restart: {next:?}"
    );
    let kept = calling_turn(&next[0]);
    assert!(
        kept.get("reasoning_content").is_some() && kept.get("reasoning").is_none(),
        "{kept}"
    );
}

/// Every new chat in a workspace sends the same system prompt, so a server reuses it and the tools after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_chats_in_one_workspace_send_the_same_system_prompt_and_each_its_own_scratch() {
    let world = World::new();
    let folder = world.folder("project");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let first = client.open(&folder).await;
    first_message(&mut client, &first).await;
    let one = last_sent(&world);
    let second = client.open(&folder).await;
    first_message(&mut client, &second).await;
    let two = last_sent(&world);
    assert_eq!(
        one["messages"][0]["content"], two["messages"][0]["content"],
        "two new chats sent different system prompts"
    );
    assert_ne!(
        scratch_in(&one),
        scratch_in(&two),
        "two chats were given one scratch folder"
    );
}

/// A page written in the chat's scratch folder is handed over with that folder, so its own files can be shown;
/// a page in the chat's folder is handed over without one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_page_in_scratch_names_its_scratch_folder_and_no_other_page_does() {
    let world = World::new();
    let folder = world.folder("scratch-page");
    // Windows runners can put scratch under RUNNER~1; that name must not trigger a RUN command.
    let temporary = world.folder("RUNNER~1");
    let temporary = temporary.to_str().unwrap();
    let backend = world.backend_in(&[
        ("TMPDIR", temporary),
        ("TMP", temporary),
        ("TEMP", temporary),
    ]);
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    first_message(&mut client, &chat).await;
    let scratch = scratch_shown(&world);
    let page = "<link rel=stylesheet href=style.css><h1>kept</h1>";
    let in_scratch =
        json!({"path": std::path::Path::new(&scratch).join("index.html"), "content": page});
    let in_folder = json!({"path": "index.html", "content": page});
    let sent = scripted(
        &mut client,
        &world,
        &chat,
        &[format!("write {in_scratch}"), format!("write {in_folder}")],
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(std::path::Path::new(&scratch).join("index.html")).ok(),
        Some(page.to_owned()),
        "the scratch page was not written: {sent}"
    );
    let list = json!({"method":"application.artifacts","params":{"session_id":chat}});
    let listed = client.about(&folder, list).await.unwrap();
    let mut handed = Vec::new();
    for saved in listed["revisions"].as_array().unwrap() {
        let file = json!({"method":"application.artifacts.file","params":{"session_id":chat,"revision_id":saved["revision_id"]}});
        handed.push(client.about(&folder, file).await.unwrap());
    }
    // Compared as shown, so a Windows path written with `\\?\` still matches its folder.
    let shown = |path: &str| file_ops::shown(std::path::Path::new(path)).to_path_buf();
    let scratch = shown(&scratch);
    let (scratch_page, folder_page): (Vec<_>, Vec<_>) = handed
        .iter()
        .partition(|file| shown(file["path"].as_str().unwrap()).starts_with(&scratch));
    assert_eq!(
        (scratch_page.len(), folder_page.len()),
        (1, 1),
        "{handed:?}\nscratch {scratch:?}\nwrites: {sent}"
    );
    let named = scratch_page[0]["scratch"].as_str().unwrap_or_default();
    assert!(
        !named.is_empty() && shown(scratch_page[0]["path"].as_str().unwrap()).starts_with(named),
        "the scratch page was not handed over with its folder: {:?}",
        scratch_page[0]
    );
    assert!(
        folder_page[0].get("scratch").is_none(),
        "{:?}",
        folder_page[0]
    );
}

/// A reopened chat keeps its scratch folder, so the files its history names are still there and allowed.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reopened_chat_keeps_its_scratch_folder_and_its_files() {
    let world = World::new();
    let folder = world.folder("project");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    first_message(&mut client, &chat).await;
    let scratch = scratch_shown(&world);
    let write =
        json!({"command": "echo kept-in-scratch > note.txt", "network": false, "workdir": scratch});
    scripted(&mut client, &world, &chat, &[format!("shell_exec {write}")]).await;
    drop(client);
    drop(backend);

    let backend = world.backend();
    let mut client = reopen(&backend, &folder, &chat).await;
    first_message(&mut client, &chat).await;
    assert_eq!(
        scratch_shown(&world),
        scratch,
        "the reopened chat was shown another scratch folder"
    );
    let read = json!({"command": "cat note.txt", "network": false, "workdir": scratch});
    scripted(&mut client, &world, &chat, &[format!("shell_exec {read}")]).await;
    let logged = logged(&world, &chat).await;
    let last = logged
        .iter()
        .rev()
        .find(|event| event.kind == kernel::EventKind::ToolObs)
        .expect("the read left no result")
        .payload
        .to_string();
    assert!(
        last.contains("kept-in-scratch") && last.contains("\"exit_code\":0"),
        "the reopened chat could not read its own scratch file: {last}"
    );
}

/// A rewound branch reopens on its chat's scratch folder, alongside the chat itself.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reopened_branch_shares_its_chats_scratch_folder() {
    let world = World::new();
    let folder = world.folder("project");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    first_message(&mut client, &chat).await;
    let scratch = scratch_shown(&world);
    let write =
        json!({"command": "echo kept-in-scratch > note.txt", "network": false, "workdir": scratch});
    scripted(&mut client, &world, &chat, &[format!("shell_exec {write}")]).await;
    let points = client
        .ask("session.rewind.points", Some(&chat), json!({}))
        .await;
    let at = points["result"]["points"][0]["id"].clone();
    let rewound = client
        .ask(
            "session.rewind",
            Some(&chat),
            json!({"at": at, "scope": "conversation"}),
        )
        .await;
    let branch = rewound["result"]["session"].as_str().unwrap().to_string();
    drop(client);
    drop(backend);

    let backend = world.backend();
    let mut client = reopen(&backend, &folder, &branch).await;
    first_message(&mut client, &branch).await;
    assert_eq!(
        scratch_shown(&world),
        scratch,
        "the reopened branch was shown another scratch folder"
    );
    let read = json!({"command": "cat note.txt", "network": false, "workdir": scratch});
    scripted(
        &mut client,
        &world,
        &branch,
        &[format!("shell_exec {read}")],
    )
    .await;
    let last = logged(&world, &branch)
        .await
        .iter()
        .rev()
        .find(|event| event.kind == kernel::EventKind::ToolObs)
        .expect("the read left no result")
        .payload
        .to_string();
    assert!(
        last.contains("kept-in-scratch") && last.contains("\"exit_code\":0"),
        "the branch could not read its chat's scratch file: {last}"
    );

    let mut original = reopen(&backend, &folder, &chat).await;
    first_message(&mut original, &chat).await;
    assert_eq!(
        scratch_shown(&world),
        scratch,
        "the chat opened beside its branch was shown another scratch folder"
    );
}

/// A step whose result is a picture carries that picture for the desktop to show on the step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_step_that_made_a_picture_carries_it_for_the_desktop() {
    const PNG: [u8; 70] = [
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x38,
        0x71, 0xe2, 0xc4, 0x7f, 0x00, 0x08, 0x0c, 0x03, 0x58, 0x1f, 0xff, 0xb6, 0xf3, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("picture-step");
    std::fs::write(folder.join("dot.png"), PNG).unwrap();
    let chat = client.open(&folder).await;
    let picture = json!({"path": "dot.png"});
    scripted(&mut client, &world, &chat, &[format!("read {picture}")]).await;
    let events = json!({"method": "sessions.events", "session_id": chat});
    let events = client.about(&folder, events).await.unwrap();
    let result = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["kind"] == "tool_result")
        .cloned()
        .unwrap();
    let images = result["images"].as_array().cloned().unwrap_or_default();
    assert_eq!(images.len(), 1, "{result}");
    assert!(
        images[0]["mime"]
            .as_str()
            .is_some_and(|mime| mime.starts_with("image/"))
    );
    assert_eq!(
        images[0]["hash"].as_str().map(str::len),
        Some(64),
        "{result}"
    );
}

/// A step that read a web address is never opened as a file; a step that read a file still is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_step_that_read_a_web_address_never_opens_it_as_a_file() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("read-url-step");
    std::fs::write(folder.join("notes.txt"), "kept\n").unwrap();
    let chat = client.open(&folder).await;
    let page = json!({"path": "https://medha.example.com/", "render": true});
    let notes = json!({"path": "notes.txt"});
    scripted(
        &mut client,
        &world,
        &chat,
        &[format!("read {page}"), format!("read {notes}")],
    )
    .await;
    let events = json!({"method": "sessions.events", "session_id": chat});
    let events = client.about(&folder, events).await.unwrap();
    let opened: Vec<Value> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["kind"] == "tool_call")
        .map(|event| event["file_path"].clone())
        .collect();
    assert_eq!(opened, [Value::Null, json!("notes.txt")], "{events}");
}

/// `read` given a web address says to fetch it with `web`, instead of failing as a missing local file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reading_a_web_address_points_to_web_not_a_missing_file() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("read-url")).await;
    let page = json!({"path": "https://medha.example.com/"});
    let picture = json!({"path": "https://medha.example.com/logo.png"});
    let raw = scripted(
        &mut client,
        &world,
        &chat,
        &[format!("read {page}"), format!("read {picture}")],
    )
    .await;
    assert_eq!(raw.matches("use `web` to fetch").count(), 2, "{raw}");
    assert!(
        !raw.contains("No such file") && !raw.contains("cannot open attachment"),
        "a web address was read as a local file: {raw}"
    );
}
