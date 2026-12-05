//! Exercise the desktop's real forms, as it asks the backend, against isolated Medha state.
use protocol::Command;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[path = "common/backend.rs"]
mod backend;

struct Bridge {
    backend: backend::Backend,
    workspace: PathBuf,
}
impl Bridge {
    fn start(workspace: &Path, home: &Path) -> Self {
        Self {
            backend: backend::Backend::start(home, &[]),
            workspace: workspace.to_path_buf(),
        }
    }
    /// The reply as a form reads it: its result, or the error it shows.
    fn call(&mut self, method: &str, params: Value) -> Value {
        match self.backend.ask(&self.workspace, method, params) {
            Ok(result) => json!({ "result": result }),
            Err(error) => json!({ "error": error }),
        }
    }
    fn ok(&mut self, method: &str, params: Value) -> Value {
        let reply = self.call(method, params);
        assert!(reply.get("error").is_none(), "{method}: {reply}");
        reply["result"].clone()
    }
}

#[test]
fn unnamed_discovered_models_have_unique_valid_names_and_both_catalogues_refresh() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("project");
    let home = root.path().join("home");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut bridge = Bridge::start(&workspace, &home);
    let profile = json!({
        "protocol": "gemini-interactions",
        "base_url": "https://generativelanguage.googleapis.com/v1",
        "model": "gemini-3.8-flash",
        "auth": "x-goog-api-key",
        "max_ctx": 1048576,
    });
    for name in ["gemini-3-8-flash", "gemini-3-8-flash-2"] {
        let saved = bridge.ok(
            "settings.model.save",
            json!({"name": "", "profile": profile, "key": "dummy-gemini-key", "default": true}),
        );
        assert_eq!(saved["name"], name);
        let desktop = bridge.ok("settings.list", json!({}));
        assert!(desktop["models"].as_array().unwrap().iter().any(|model| {
            model["name"] == name
                && model["profile"]["model"] == "gemini-3.8-flash"
                && model["default"] == true
        }));
        let reply = bridge.ok(
            protocol::ReadResource::METHOD,
            json!(protocol::ReadResource::Models),
        );
        let protocol::ResourceResult::Models(catalogue) = serde_json::from_value(reply).unwrap()
        else {
            panic!("the TUI model catalogue was not returned");
        };
        assert!(catalogue.profiles.iter().any(|model| {
            model.name == name && model.model == "gemini-3.8-flash" && model.default
        }));
    }
    let config: runtime::config::Config =
        toml::from_str(&std::fs::read_to_string(home.join("config.toml")).unwrap()).unwrap();
    assert_eq!(config.models.len(), 2);
    assert_eq!(config.default_model.as_deref(), Some("gemini-3-8-flash-2"));

    // More keys for the same server are kept in the order they were added,
    // the same key is not taken twice, and no key is ever written to settings.
    let server = "https://generativelanguage.googleapis.com/v1";
    let another = |key: &str| json!({"group": "model", "id": server, "key": key, "add": true});
    bridge.ok("settings.keys.set", another("dummy-second-key"));
    bridge.ok("settings.keys.set", another("dummy-third-key"));
    for taken in ["dummy-gemini-key", "dummy-third-key"] {
        let twice = bridge.call("settings.keys.set", another(taken));
        assert!(twice.get("error").is_some(), "{twice}");
    }
    let extra =
        |bridge: &mut Bridge| bridge.ok("settings.keys", json!({}))["models"][0]["extra"].clone();
    let both = json!([{"slot": 2, "present": true}, {"slot": 3, "present": true}]);
    assert_eq!(extra(&mut bridge), both);
    let settings = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(
        !settings.contains("dummy-"),
        "a key was written to settings"
    );

    bridge.ok(
        "settings.keys.remove",
        json!({"group": "model", "id": server, "slot": 2}),
    );
    assert_eq!(extra(&mut bridge), json!([{"slot": 3, "present": true}]));
    let reply = bridge.ok(
        protocol::ReadResource::METHOD,
        json!(protocol::ReadResource::Models),
    );
    let protocol::ResourceResult::Models(catalogue) = serde_json::from_value(reply).unwrap() else {
        panic!("the TUI model catalogue was not returned");
    };
    assert_eq!(
        catalogue.profiles[0].extra_keys,
        [3],
        "the terminal sees the same keys"
    );
}

#[test]
fn of_several_saves_made_from_the_same_text_one_is_kept_and_the_rest_are_told() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace = workspace.canonicalize().unwrap();
    // Two Medhas with homes of their own edit the one project.
    let homes = [root.path().join("home-a"), root.path().join("home-b")];
    let _backends = homes
        .each_ref()
        .map(|home| backend::Backend::start(home, &[]));

    for round in 0..5 {
        let before = std::fs::read_to_string(workspace.join("MEDHA.md")).unwrap_or_default();
        let together = std::sync::Arc::new(std::sync::Barrier::new(4));
        let editors: Vec<_> = (0..4)
            .map(|editor| {
                let (workspace, before, together) =
                    (workspace.clone(), before.clone(), together.clone());
                let mut client = backend::Backend::join(&homes[editor % 2]);
                std::thread::spawn(move || {
                    let content = format!("round {round}, editor {editor}");
                    let save = json!({"kind": "project", "before": before, "content": content});
                    together.wait();
                    client
                        .ask(&workspace, "instructions.save", save)
                        .map(|_| content)
                })
            })
            .collect();
        let outcomes: Vec<_> = editors
            .into_iter()
            .map(|editor| editor.join().unwrap())
            .collect();
        let kept: Vec<_> = outcomes.iter().flatten().collect();
        assert_eq!(kept.len(), 1, "round {round}: {outcomes:?}");
        let written = std::fs::read_to_string(workspace.join("MEDHA.md")).unwrap();
        assert_eq!(&written, kept[0], "the file is not the save that was kept");
    }
}

#[test]
fn a_chatgpt_sign_in_through_the_backend_lists_plan_models_and_never_hands_out_a_token() {
    use test_support::fake_openai::{FakeOpenAi, Grant};
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("project");
    let home = root.path().join("home");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let server = tokio::runtime::Runtime::new().unwrap();
    let fake = server.block_on(FakeOpenAi::start());
    let mut bridge = Bridge {
        backend: backend::Backend::start(&home, &[("MEDHA_CHATGPT_ISSUER", fake.url.clone())]),
        workspace: workspace.clone(),
    };
    let mut replies = Vec::new();
    let link_of = |reply: &Value| -> std::collections::HashMap<String, String> {
        url::Url::parse(reply["link"].as_str().unwrap())
            .unwrap()
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    };

    // A sheet that started twice: naming the older sign-in touches nothing newer.
    let older = bridge.ok("settings.chatgpt.begin", json!({}));
    let begun = bridge.ok("settings.chatgpt.begin", json!({}));
    bridge.ok("settings.chatgpt.cancel", json!({"id": older["id"]}));
    let stale = bridge.call("settings.chatgpt.finish", json!({"id": older["id"]}));
    assert!(
        stale["error"]
            .as_str()
            .unwrap()
            .contains("newer ChatGPT sign-in")
    );

    // The surface opens the link; the browser comes back while another call waits for it.
    let finish_in_background = |id: Value| {
        let (home, workspace) = (home.clone(), workspace.clone());
        std::thread::spawn(move || {
            let mine = json!({ "id": id });
            backend::Backend::join(&home).ask(&workspace, "settings.chatgpt.finish", mine)
        })
    };
    let come_back = |link: &std::collections::HashMap<String, String>, issued: &str| {
        let port = url::Url::parse(&link["redirect_uri"])
            .unwrap()
            .port()
            .unwrap();
        let back = format!(
            "GET /auth/callback?code=c&state={}{issued} HTTP/1.1\r\nHost: x\r\n\r\n",
            link["state"]
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) {
                stream.write_all(back.as_bytes()).unwrap();
                let mut page = String::new();
                let _ = std::io::Read::read_to_string(&mut stream, &mut page);
                if page.contains("Signed in") {
                    return;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the sign-in never listened"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    // OpenAI turns down a new registration's first code swap, as it did on a real sign-in;
    // its guide says to authorize again as the issued client, never to register anew.
    let link = link_of(&begun);
    fake.token("400 Bad Request", json!({"error": "invalid_grant"}));
    let waiting = finish_in_background(begun["id"].clone());
    come_back(&link, "&client_id=oaiapp_1");
    let again = waiting.join().unwrap().unwrap();
    let retry = link_of(&again["again"]);
    assert_eq!(retry["client_id"], "oaiapp_1");
    assert!(
        !retry.contains_key("agent_name_hint"),
        "only a first registration names Medha"
    );
    assert_eq!(retry["ext_agent_host_id"], link["ext_agent_host_id"]);

    // The returning callback may leave out the client ID; the one kept for the attempt is used.
    fake.grant(Grant {
        client_id: "oaiapp_1",
        subject: "user-1",
        nonce: &retry["nonce"],
        scope: "chatgpt.tokens.use.direct email offline_access openid profile resource.invoke",
        refresh: "r1",
        expires_in: 3600,
    });
    let waiting = finish_in_background(again["again"]["id"].clone());
    come_back(&retry, "");
    let finished = waiting.join().unwrap().unwrap();

    // Each swap proves this attempt's PKCE and repeats its exact callback and resource.
    let swaps: Vec<_> = fake
        .seen()
        .into_iter()
        .filter(|(request, _)| request == "POST /api/accounts/oauth/token")
        .map(|(_, form)| -> std::collections::HashMap<String, String> {
            url::form_urlencoded::parse(form.as_bytes())
                .into_owned()
                .collect()
        })
        .collect();
    assert_eq!(swaps.len(), 2);
    for (swap, link) in swaps.iter().zip([&link, &retry]) {
        use base64::Engine;
        use sha2::Digest;
        let proof = sha2::Sha256::digest(swap["code_verifier"].as_bytes());
        let proof = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(proof);
        assert_eq!(proof, link["code_challenge"]);
        assert_eq!(swap["redirect_uri"], link["redirect_uri"]);
        assert_eq!(swap["resource"], link["resource"]);
        assert_eq!(swap["client_id"], "oaiapp_1");
    }
    assert_eq!(finished["account"]["email"], "user-1@example.test");
    assert_eq!(finished["account"]["plan_enabled"], true);
    replies.push(finished);

    // A plan model lists the account's models with its token, never a saved key.
    let profile = json!({"protocol": "open-ai-responses", "base_url": format!("{}/v1", fake.url), "model": "discovery", "auth": "chatgpt-plan"});
    let models = bridge.ok("settings.model.discover", json!({"profile": profile}));
    assert_eq!(models["models"][0]["id"], "gpt-plan");
    let listed = fake
        .seen()
        .into_iter()
        .find(|(request, _)| request == "GET /v1/models")
        .unwrap();
    assert_eq!(listed.1, "authorization: bearer access-r1");
    let accounts = bridge.ok("settings.chatgpt.accounts", json!({}));
    assert_eq!(accounts["accounts"][0]["active"], true);
    replies.extend([begun, models, accounts.clone()]);
    for reply in &replies {
        assert!(
            !reply.to_string().contains("access-r1"),
            "an answer carried the token: {reply}"
        );
    }

    // Continuing with ChatGPT again while signed in uses that account: no browser, no new registration.
    let reused = bridge.ok("settings.chatgpt.begin", json!({}));
    assert_eq!(reused["account"]["client_id"], "oaiapp_1", "{reused}");
    assert!(
        reused.get("link").is_none(),
        "no sign-in is opened: {reused}"
    );
    let listed = bridge.ok("settings.chatgpt.accounts", json!({}));
    assert_eq!(
        listed["accounts"].as_array().unwrap().len(),
        1,
        "still one registration"
    );
    // Only asking for another account registers a new one.
    let another = bridge.ok("settings.chatgpt.begin", json!({"another": true}));
    assert_eq!(link_of(&another)["client_id"], "dynamic_agent_client");
    bridge.ok("settings.chatgpt.cancel", json!({"id": another["id"]}));

    // A cancelled sign-in has nothing left to finish.
    bridge.ok("settings.chatgpt.begin", json!({"client_id": "oaiapp_1"}));
    bridge.ok("settings.chatgpt.cancel", json!({}));
    let finish = bridge.call("settings.chatgpt.finish", json!({}));
    assert!(
        finish["error"]
            .as_str()
            .unwrap()
            .contains("Start a ChatGPT sign-in first")
    );

    // Signing out ends the session at OpenAI and keeps the account for later.
    let out = bridge.ok(
        "settings.chatgpt.sign_out",
        json!({"client_id": "oaiapp_1"}),
    );
    assert_eq!(out["revoked"], true);
    let after = bridge.ok("settings.chatgpt.accounts", json!({}));
    assert_eq!(after["accounts"][0]["signed_in"], false);
    // Signed out, a plain continue signs that account in again as its own registration.
    let again = bridge.ok("settings.chatgpt.begin", json!({}));
    assert_eq!(
        link_of(&again)["client_id"],
        "oaiapp_1",
        "not a new registration"
    );
    assert!(!link_of(&again).contains_key("agent_name_hint"));
    bridge.ok("settings.chatgpt.cancel", json!({"id": again["id"]}));

    // The terminal's names reach the same backend calls and get the same answers.
    assert_eq!(bridge.ok("application.chatgpt.accounts", json!({})), after);
    for key in ["sk-ant-api03-abc", "sk-abc123", "nothing-known"] {
        let asked = json!({ "key": key });
        assert_eq!(
            bridge.ok("application.models.recognise_key", asked.clone()),
            bridge.ok("settings.model.recognise_key", asked),
            "{key}"
        );
    }
    drop(server);
}

#[test]
fn a_key_for_another_provider_is_neither_sent_nor_saved_unless_the_user_insists() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("project");
    let home = root.path().join("home");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let mut bridge = Bridge::start(&workspace, &home);
    const HELD: &str =
        "This key looks like it belongs to OpenRouter, so it was not sent to OpenAI.";
    const OPENAI: &str = "https://api.openai.com/v1";
    let profile = json!({"protocol": "open-ai-responses", "base_url": OPENAI, "model": "gpt-x", "auth": "bearer"});
    let form = json!({"name": "mine", "profile": profile, "key": "sk-or-v1-abc"});

    // Each answer comes before any request: a sent key would fail on the network or with 401 instead.
    for method in [
        "settings.model.discover",
        "settings.model.test",
        "settings.model.save",
    ] {
        let reply = bridge.call(method, form.clone());
        assert_eq!(reply["error"], HELD, "{method}: {reply}");
    }
    // The terminal reads a key before using it, and shows the same words.
    let checked = bridge.ok(
        "application.models.check_key",
        json!({"base_url": OPENAI, "key": "sk-or-v1-abc"}),
    );
    assert_eq!(checked, json!({"held_back": HELD, "warning": null}));
    let admin = bridge.ok(
        "application.models.check_key",
        json!({"base_url": OPENAI, "key": "sk-admin-abc"}),
    );
    assert!(admin["held_back"].is_null() && admin["warning"].is_string());
    assert_eq!(bridge.ok("settings.list", json!({}))["models"], json!([]));

    let mut insisted = form;
    insisted["allow_other_provider"] = json!(true);
    bridge.ok("settings.model.save", insisted);
    let saved = &bridge.ok("settings.list", json!({}))["models"][0];
    assert_eq!(
        (&saved["name"], &saved["key_present"]),
        (&json!("mine"), &json!(true))
    );

    // Replacing the key or adding one more is held back the same way, from either surface.
    let routes = |allow: bool| {
        let key = |n: u8| protocol::Secret(format!("sk-or-v1-{n}{allow}"));
        [
            (
                "application.resources.change",
                json!(protocol::ChangeResource::UpdateModelKey {
                    name: "mine".into(),
                    key: key(1),
                    allow_other_provider: allow
                }),
            ),
            (
                "application.resources.change",
                json!(protocol::ChangeResource::AddModelKey {
                    name: "mine".into(),
                    key: key(2),
                    allow_other_provider: allow
                }),
            ),
            (
                "settings.keys.set",
                json!({"group": "model", "id": OPENAI, "key": key(3), "allow_other_provider": allow}),
            ),
            (
                "settings.keys.set",
                json!({"group": "model", "id": OPENAI, "key": key(4), "add": true, "allow_other_provider": allow}),
            ),
        ]
    };
    for (method, params) in routes(false) {
        let reply = bridge.call(method, params);
        let error = reply["error"].as_str().unwrap_or_default();
        assert!(error.contains(HELD), "{method}: {reply}");
    }
    for (method, params) in routes(true) {
        bridge.ok(method, params);
    }
}

#[test]
fn a_server_that_will_not_list_stands_in_only_its_own_catalogue_for_both_surfaces() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("project");
    let home = root.path().join("home");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let mut bridge = Bridge::start(&workspace, &home);
    // Nothing listens on port 9, so the live listing fails at once.
    let closed = "http://127.0.0.1:9/v1";
    let named = json!({"protocol":"open-ai-chat","base_url":closed,"model":"discovery","auth":"none","provider_id":"deepseek"});
    let desktop = bridge.ok("settings.model.discover", json!({"profile": named}));
    assert!(
        !desktop["models"].as_array().unwrap().is_empty(),
        "the provider's catalogue stands in"
    );
    assert!(
        desktop["unverified"]
            .as_str()
            .is_some_and(|why| !why.is_empty()),
        "and says why"
    );
    let terminal = bridge.ok(
        "application.models.discover",
        json!({"protocol":"open-ai-chat","base_url":closed,"auth":"none","key":"","provider_id":"deepseek"}),
    );
    assert_eq!(
        terminal["models"], desktop["models"],
        "both surfaces get the same rows"
    );

    // A server of one's own has no catalogue: the failure is the answer, never another provider's list.
    let own =
        json!({"protocol":"open-ai-chat","base_url":closed,"model":"discovery","auth":"none"});
    let refused = bridge.call("settings.model.discover", json!({"profile": own}));
    assert!(refused["error"].is_string(), "{refused}");
}

#[test]
fn desktop_forms_share_model_limits_instructions_and_skill_state_with_medha() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("project");
    let home = root.path().join("home");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let mut bridge = Bridge::start(&workspace, &home);
    let profile = json!({"protocol":"open-ai-chat","base_url":"http://127.0.0.1:11434/v1","model":"local-test","auth":"none","max_ctx":32768,"max_output_tokens":4096,"image_input":"native"});
    bridge.ok(
        "settings.model.save",
        json!({"name":"local-test","profile":profile,"default":true}),
    );
    let settings = bridge.ok("settings.list", json!({}));
    assert_eq!(settings["models"][0]["profile"]["max_ctx"], 32768);
    assert_eq!(settings["models"][0]["profile"]["max_output_tokens"], 4096);
    assert_eq!(settings["models"][0]["default"], true);
    assert!(settings["models"][0].get("key").is_none());
    assert!(!settings["catalogue_revision"].as_str().unwrap().is_empty());
    assert!(
        settings["unavailable_providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "anthropic" && row["reason"].is_string())
    );
    let protocols = settings["protocols"].as_array().unwrap();
    for option in protocols {
        // Picker values must deserialize as the actual shared protocol enum.
        let _: kernel::Protocol = serde_json::from_value(option["value"].clone()).unwrap();
    }
    let chat = protocols
        .iter()
        .find(|row| row["value"] == "open-ai-chat")
        .unwrap();
    assert_eq!(chat["available"], true);
    assert_eq!(chat["discovery"], true);
    assert!(
        chat["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "Ollama (local)" && row["auth"] == "none")
    );
    let gemini = protocols
        .iter()
        .find(|row| row["value"] == "gemini-interactions")
        .unwrap();
    let google = gemini["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["id"] == "google")
        .unwrap();
    assert_eq!(google["auth"], "x-goog-api-key");
    assert_eq!(
        google["url"],
        "https://generativelanguage.googleapis.com/v1"
    );
    assert!(
        gemini["providers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| !row["name"].as_str().unwrap().contains("Ollama"))
    );
    let anthropic = protocols
        .iter()
        .find(|row| row["value"] == "anthropic-messages")
        .unwrap();
    assert_eq!(
        (&anthropic["available"], &anthropic["discovery"]),
        (&json!(false), &json!(false))
    );
    // A pasted key is read as it would be saved; a known but unsupported provider says why.
    let pasted = bridge.ok(
        "settings.model.recognise_key",
        json!({"key": "Bearer sk-ant-api03-abc"}),
    );
    assert_eq!(pasted["match"], "one");
    assert_eq!(
        (
            &pasted["providers"][0]["id"],
            &pasted["providers"][0]["available"]
        ),
        (&json!("anthropic"), &json!(false))
    );
    assert!(pasted["providers"][0]["reason"].is_string());
    let admin = bridge.ok(
        "settings.model.recognise_key",
        json!({"key": "sk-admin-abc"}),
    );
    assert_eq!(admin["providers"][0]["id"], "openai");
    assert!(admin["warning"].is_string());
    // New OpenAI setups use Responses; it lists models like Chat.
    let responses = protocols
        .iter()
        .find(|row| row["value"] == "open-ai-responses")
        .unwrap();
    assert_eq!(
        (&responses["available"], &responses["discovery"]),
        (&json!(true), &json!(true))
    );
    let openai = responses["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "openai");
    assert_eq!(openai.unwrap()["url"], "https://api.openai.com/v1");

    // Exercise discovery over the real desktop bridge using its picker value.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let (mut socket, _) = loop {
            match listener.accept() {
                Ok(connection) => break connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "discovery did not reach the server"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("discovery server: {error}"),
            }
        };
        // An accepted socket can inherit the listener's non-blocking mode.
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut input = BufReader::new(socket.try_clone().unwrap());
        let mut line = String::new();
        input.read_line(&mut line).unwrap();
        assert!(line.starts_with("GET /v1/models "), "{line}");
        loop {
            line.clear();
            assert!(input.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
        }
        let body = r#"{"data":[{"id":"discovered-local-model"}]}"#;
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    let found = bridge.ok("settings.model.discover", json!({"profile": {
        "protocol": chat["value"], "base_url": endpoint, "model": "model-discovery", "auth": "none"
    }}));
    assert_eq!(found["models"][0]["id"], "discovered-local-model");
    server.join().unwrap();
    let defaults = bridge.ok("settings.defaults", json!({}));
    assert_eq!(defaults["profile"], "local-test");
    let mut invalid = profile.clone();
    invalid["max_ctx"] = json!(0);
    assert!(
        bridge
            .call(
                "settings.model.save",
                json!({"name":"bad","profile":invalid})
            )
            .get("error")
            .is_some()
    );
    bridge.ok(
        "instructions.save",
        json!({"kind":"agents","before":"","content":"Use readable tools."}),
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("AGENTS.md")).unwrap(),
        "Use readable tools."
    );
    assert!(
        bridge
            .call(
                "instructions.save",
                json!({"kind":"agents","before":"","content":"overwrite"})
            )
            .get("error")
            .is_some()
    );
    assert!(
        bridge
            .call(
                "instructions.save",
                json!({"kind":"../../escape","content":"no"})
            )
            .get("error")
            .is_some()
    );
    let source = root.path().join("skill");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("SKILL.md"),"---\nname: simple-test\ndescription: Read source before editing\n---\n\nRead the source and explain it.\n").unwrap();
    bridge.ok("extensions.skill.install", json!({"source":source}));
    bridge.ok(
        "extensions.skill.configure",
        json!({"name":"simple-test","enabled":false}),
    );
    let catalog = bridge.ok("extensions.list", json!({}));
    assert_eq!(catalog["skills"][0]["enabled"], false);
    assert!(home.join("skills/simple-test/SKILL.disabled").exists());
    bridge.ok(
        "extensions.skill.configure",
        json!({"name":"simple-test","enabled":true}),
    );
    assert!(!home.join("skills/simple-test/SKILL.disabled").exists());
    // A stand-in must be a saved model, and leaves the list when it is removed.
    let unknown = bridge.call("settings.fallback.save", json!({"names":["nobody"]}));
    assert!(unknown.get("error").is_some(), "{unknown}");
    bridge.ok(
        "settings.fallback.save",
        json!({"names":["local-test","local-test"]}),
    );
    let listed = bridge.ok("settings.list", json!({}));
    assert_eq!(listed["fallback"], json!(["local-test"]));
    bridge.ok("settings.model.remove", json!({"name":"local-test"}));
    let emptied = bridge.ok("settings.list", json!({}));
    assert!(emptied["models"].as_array().unwrap().is_empty());
    assert_eq!(emptied["fallback"], json!([]));
}

#[test]
fn the_keys_form_lists_only_what_needs_a_key_never_shows_one_and_refuses_the_rest() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("project");
    let home = root.path().join("home");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        r#"
default_model = "cloud"

[models.cloud]
protocol = "open-ai-chat"
base_url = "https://api.example.com/v1"
model = "big"
auth = "bearer"

[models.local]
protocol = "open-ai-chat"
base_url = "http://127.0.0.1:8080/v1"
model = "small"
auth = "none"
"#,
    )
    .unwrap();
    let mut bridge = Bridge::start(&workspace, &home);
    let cloud = "https://api.example.com/v1";
    bridge.ok(
        "settings.keys.set",
        json!({"group": "model", "id": cloud, "key": "dummy-cloud-key"}),
    );

    let listed = bridge.ok("settings.keys", json!({}));
    let models = listed["models"].as_array().unwrap();
    assert_eq!(models.len(), 1, "{listed}");
    assert_eq!(models[0]["id"], cloud);
    assert_eq!(models[0]["label"], "cloud");
    assert_eq!(models[0]["present"], true);
    assert_eq!(listed["search"].as_array().unwrap().len(), 2);
    assert!(!listed.to_string().contains("dummy-cloud-key"), "{listed}");

    for (params, refusal) in [
        (
            json!({"group": "model", "id": "https://attacker.example/v1", "key": "k"}),
            "No saved model uses that endpoint",
        ),
        (
            json!({"group": "search", "id": "duckduckgo", "key": "k"}),
            "That search provider has no key",
        ),
        (
            json!({"group": "mcp", "id": "nope", "key": "k"}),
            "MCP server not found",
        ),
        (
            json!({"group": "model", "id": cloud, "key": "  "}),
            "Paste the key first",
        ),
        (
            json!({"group": "other", "id": "x", "key": "k"}),
            "Unknown key",
        ),
    ] {
        let reply = bridge.call("settings.keys.set", params.clone());
        assert_eq!(reply["error"], refusal, "{params}");
    }
}
