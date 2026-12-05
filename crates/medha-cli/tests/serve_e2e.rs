//! `medha serve` as its clients meet it: many chats in one process, two clients
//! on one chat, a message sent mid-turn, an approval answered once, and a chat
//! that outlives the backend that was running it.
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};

const SECRET: &str = "sk-zz-never-on-the-wire";
const WAIT: Duration = Duration::from_secs(60);

#[path = "common/editor_checks.rs"]
mod editor_checks;

#[cfg(unix)]
#[path = "serve_e2e/answering.rs"]
mod answering;
#[path = "serve_e2e/autopilot.rs"]
mod autopilot;
#[path = "serve_e2e/checkpoint_caps.rs"]
mod checkpoint_caps;

#[path = "serve_e2e/cleanup.rs"]
mod cleanup;
#[path = "serve_e2e/custom_connector.rs"]
mod custom_connector;
#[path = "serve_e2e/deleting.rs"]
mod deleting;
#[path = "serve_e2e/folders.rs"]
mod folders;
#[path = "serve_e2e/intake.rs"]
mod intake;
#[path = "serve_e2e/modes.rs"]
mod modes;
#[path = "serve_e2e/pins.rs"]
mod pins;
#[path = "serve_e2e/plugin_write.rs"]
mod plugin_write;
#[path = "serve_e2e/real_use.rs"]
mod real_use;
#[path = "serve_e2e/remembered.rs"]
mod remembered;
#[path = "serve_e2e/skill_install.rs"]
mod skill_install;
#[path = "serve_e2e/skill_write.rs"]
mod skill_write;
#[path = "serve_e2e/stored.rs"]
mod stored;
#[path = "serve_e2e/summary.rs"]
mod summary;
#[path = "serve_e2e/tui_intake.rs"]
mod tui_intake;

fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut request = Vec::new();
    loop {
        let mut chunk = [0u8; 8192];
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        request.extend_from_slice(&chunk[..read]);
        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&request[..end]).to_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok())
                .unwrap_or(0);
            if request.len() >= end + 4 + length {
                return Some((
                    headers.to_string(),
                    request[end + 4..end + 4 + length].to_vec(),
                ));
            }
        }
    }
}

fn respond(stream: &mut TcpStream, kind: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// The person's words, without the chat's details Medha puts before its first message.
fn persons_words(text: &str) -> &str {
    text.strip_prefix("<environment>\n")
        .and_then(|rest| rest.split_once("\n</environment>\n\n"))
        .map_or(text, |(_, words)| words)
}

fn last_user(body: &Value) -> String {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find(|message| message["role"] == "user")
        .map(|message| match &message["content"] {
            Value::String(text) => persons_words(text).to_owned(),
            other => other.to_string(),
        })
        .unwrap_or_default()
}

fn user_texts(body: &Value) -> String {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| message["role"] == "user")
        .map(|message| match &message["content"] {
            Value::String(text) => json!(persons_words(text)).to_string(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Largest request the SIZE_LIMIT_SERVER takes: room for a 4 MiB image, not more.
const SERVER_SIZE_LIMIT: usize = 6_000_000;

/// Echoes the last user message. One containing HOLD is answered only once
/// released; one starting with RUN is answered with a shell command first.
fn answer(mut stream: TcpStream, seen: mpsc::Sender<Value>, release: &Mutex<mpsc::Receiver<()>>) {
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let Some((line, body)) = read_request(&mut stream) else {
        return;
    };
    let target = line.split_whitespace().nth(1).unwrap_or_default();
    let chat_path = target == "/v1/chat/completions"
        || url::Url::parse(target).is_ok_and(|url| url.path() == "/v1/chat/completions");
    if !line.starts_with("post ") || !chat_path {
        let models = r#"{"data":[{"id":"test-model","context_length":128000}]}"#;
        return respond(&mut stream, "application/json", models);
    }
    let mut body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    // Test-only request evidence; never part of the model response or Medha's
    // event log. All credentials used by this server are dummy values.
    body["_test_authorization"] = json!(
        line.lines()
            .find_map(|header| header.strip_prefix("authorization:"))
            .map(str::trim)
    );
    body["_test_company"] = json!(
        line.lines()
            .find_map(|header| header.strip_prefix("x-company:"))
            .map(str::trim)
    );
    let asked = last_user(&body);
    let ran = body["messages"]
        .as_array()
        .is_some_and(|all| all.iter().any(|message| message["role"] == "tool"));
    let _ = seen.send(body.clone());
    // A chat that names a text-only server gets one: it takes no images, and
    // says so the way a local server set to allow none does.
    let raw = body.to_string();
    let refuse = |stream: &mut TcpStream, refusal: &str| {
        let _ = write!(
            stream,
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{refusal}",
            refusal.len()
        );
    };
    // Thinking fields sent back on assistant turns, as a strict schema sees them one at a time.
    let carries = |field: &str| {
        body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|message| message["role"] == "assistant" && message.get(field).is_some())
    };
    // STRICT_SERVER refuses both fields, naming the first it meets as strict validators do.
    if raw.contains("STRICT_SERVER") && carries("reasoning_content") {
        return refuse(
            &mut stream,
            r#"{"error":{"message":"[{'type': 'extra_forbidden', 'loc': ('body', 'messages', 2, 'reasoning_content'), 'msg': 'Extra inputs are not permitted'}]","code":400}}"#,
        );
    }
    if (raw.contains("STRICT_SERVER") || raw.contains("PICKY_SERVER")) && carries("reasoning") {
        // PICKY_SERVER reads `reasoning_content` but has no `reasoning` field.
        return refuse(
            &mut stream,
            r#"{"error":{"message":"Unsupported parameter: 'messages[2].reasoning'","type":"invalid_request_error","code":400}}"#,
        );
    }
    if raw.contains("TEXT_ONLY_SERVER") && raw.contains("\"image_url\"") {
        return refuse(
            &mut stream,
            r#"{"error":{"message":"At most 0 image(s) may be provided in one prompt. (parameter=image)","type":"BadRequestError","param":"image","code":400}}"#,
        );
    }
    // One that reads images but refuses a large request, in words of its own.
    if raw.contains("SIZE_LIMIT_SERVER") && raw.len() > SERVER_SIZE_LIMIT {
        return refuse(
            &mut stream,
            r#"{"error":{"message":"request rejected by the gateway","code":400}}"#,
        );
    }
    // A message left unanswered arrives joined to the next; the newest part decides.
    if asked
        .rsplit("\n\n")
        .next()
        .unwrap_or(&asked)
        .contains("HOLD")
    {
        let _ = release.lock().unwrap().recv_timeout(WAIT);
    }
    if body["stream"] == false {
        return respond(&mut stream, "application/json", &json!({"choices":[{"message":{"role":"assistant","content":format!("echo: {asked}")},"finish_reason":"stop"}]}).to_string());
    }
    let read_completed = body["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .is_some_and(|message| message["role"] == "tool");
    // Autopilot's reviewer: allows what carries REVIEW_ALLOW, answers late for REVIEW_SLOW, and is unsure otherwise.
    let reviewing = body["messages"][0]["content"]
        .as_str()
        .is_some_and(|system| system.starts_with("You review one action"));
    let events = if reviewing {
        // Only the action under review counts; the transcript above it holds the whole script.
        let action = asked.split("<action>").nth(1).unwrap_or_default();
        if action.contains("REVIEW_SLOW") {
            std::thread::sleep(Duration::from_secs(6));
        }
        let verdict = if action.contains("REVIEW_ALLOW") || action.contains("REVIEW_SLOW") {
            "ALLOW — the person asked for this step"
        } else {
            "UNSURE the request does not say"
        };
        vec![
            json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": verdict}}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        ]
    } else if asked.starts_with("Call medha_setup_echo") {
        let call = json!({"index":0,"id":"setup-test","type":"function","function":{"name":"medha_setup_echo","arguments":"{\"value\":\"medha-check\"}"}});
        vec![
            json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[call]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ]
    } else if let Some(elements) = asked
        .strip_prefix("DRAW ")
        .or_else(|| asked.strip_prefix("DRAWLIST "))
        .filter(|_| !read_completed)
    {
        // DRAWLIST sends the elements as a list, where the tool takes JSON text.
        let elements = if asked.starts_with("DRAWLIST ") {
            serde_json::from_str::<Value>(elements).unwrap()
        } else {
            json!(elements)
        };
        let name = body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .find(|name| name.ends_with("drawing__create_view"))
            .expect("the drawing tool was not offered to the model");
        let call = json!({"index":0,"id":"drawing-call","type":"function",
            "function":{"name":name,"arguments":json!({"elements":elements}).to_string()}});
        vec![
            json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[call]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ]
    } else if let Some(path) = asked.strip_prefix("READ_PATH ").filter(|_| !read_completed) {
        let arguments = json!({"path":path});
        let call = json!({"index":0,"id":"read_path","type":"function",
            "function":{"name":"read","arguments":arguments.to_string()}});
        vec![
            json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[call]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ]
    } else if let Some(rest) = asked.strip_prefix("WRITE ").filter(|_| !read_completed) {
        // WRITE <path> then a newline, then the file's contents.
        let (path, content) = rest.split_once('\n').unwrap_or((rest, ""));
        let arguments = json!({"path": path, "content": content});
        let call = json!({"index": 0, "id": "write_1", "type": "function",
            "function": {"name": "write", "arguments": arguments.to_string()}});
        vec![
            json!({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [call]}}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        ]
    } else if (asked.starts_with("RUN ") || asked.starts_with("BACKGROUND")) && !ran {
        shell_call(&body, &asked, "call_1")
    } else if let Some(plan) = asked.strip_prefix("THINK ").filter(|_| !ran) {
        // THINK <plan> `command` thinks aloud in the field most servers stream, then runs the command.
        let thought = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": format!("plan: {plan}")}}]});
        std::iter::once(thought)
            .chain(shell_call(&body, &asked, "think_1"))
            .collect()
    } else if let Some(call) = script_call(&body, &asked) {
        // SCRIPT then one `tool arguments-json` per line, each sent once the last has its result.
        vec![
            json!({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [call]}}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        ]
    } else if let Some(pieces) = asked
        .strip_prefix("BURST ")
        .and_then(|n| n.trim().parse::<usize>().ok())
    {
        // BURST <n> streams the reply in n tiny pieces, as a fast model does.
        let mut pieces: Vec<Value> = (0..pieces)
            .map(|i| json!({"choices": [{"index": 0, "delta": {"content": format!("{i} ")}}]}))
            .collect();
        pieces.push(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}));
        pieces
    } else if let Some(results) = repeat_left(&body, &asked) {
        // REPEAT <n> sends the same command again until n results came back.
        shell_call(&body, &asked, &format!("repeat_{results}"))
    } else {
        let text = format!("echo: {asked}");
        vec![
            json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": text}}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        ]
    };
    let mut stream_body = String::new();
    for event in events {
        stream_body.push_str(&format!("data: {event}\n\n"));
    }
    // USAGE reports what the call used, as an OpenAI-style server's final chunk does.
    if asked.contains("USAGE") {
        let usage = json!({"choices": [], "usage": {"prompt_tokens": 1200, "completion_tokens": 34,
            "prompt_tokens_details": {"cached_tokens": 1000}}});
        stream_body.push_str(&format!("data: {usage}\n\n"));
    }
    stream_body.push_str("data: [DONE]\n\n");
    respond(&mut stream, "text/event-stream", &stream_body);
}

/// A shell call whose command is the first `quoted` part of the message, if there is one.
fn shell_call(body: &Value, asked: &str, id: &str) -> Vec<Value> {
    let shell = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .find(|name| name.contains("shell") && name.contains("exec"))
        .unwrap_or("shell_exec");
    let command = asked
        .split('`')
        .nth(1)
        .unwrap_or("touch made-by-the-test.txt");
    let mut arguments = json!({"command": command, "network": false});
    if asked.starts_with("BACKGROUND") {
        arguments["background"] = json!(true);
    }
    let call = json!({"index": 0, "id": id, "type": "function",
        "function": {"name": shell, "arguments": arguments.to_string()}});
    vec![
        json!({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [call]}}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
    ]
}

/// The next call of a `SCRIPT` message, by how many results have come back. A sub-agent's
/// brief carries its script after `Task:`, up to the blank line that ends the task.
fn script_call(body: &Value, asked: &str) -> Option<Value> {
    let lines = match asked.strip_prefix("SCRIPT\n") {
        Some(lines) => lines,
        None => asked
            .split_once("Task:\nSCRIPT\n")
            .map(|(_, rest)| rest.split("\n\n").next().unwrap_or_default())?,
    };
    let messages = body["messages"].as_array()?;
    let is_tool = |message: &&Value| message["role"] == "tool";
    let results = messages.iter().filter(is_tool).count();
    // Steps count from this message, so a later script in the same chat starts at its own first line.
    let step = messages
        .iter()
        .rev()
        .take_while(|message| message["role"] != "user")
        .filter(is_tool)
        .count();
    let (tool, arguments) = lines.lines().nth(step)?.split_once(' ')?;
    Some(
        json!({"index": 0, "id": format!("script_{results}"), "type": "function",
        "function": {"name": tool, "arguments": arguments}}),
    )
}

/// How many results a `REPEAT <n>` message has had, while fewer than n.
fn repeat_left(body: &Value, asked: &str) -> Option<usize> {
    let wanted: usize = asked
        .strip_prefix("REPEAT ")?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let results = body["messages"]
        .as_array()?
        .iter()
        .filter(|message| message["role"] == "tool")
        .count();
    (results < wanted).then_some(results)
}

struct Provider {
    url: String,
    seen: mpsc::Receiver<Value>,
    release: mpsc::Sender<()>,
}

impl Provider {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (seen_tx, seen) = mpsc::channel();
        let (release, held) = mpsc::channel::<()>();
        let held = Arc::new(Mutex::new(held));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (seen, held) = (seen_tx.clone(), held.clone());
                std::thread::spawn(move || answer(stream, seen, &held));
            }
        });
        Self { url, seen, release }
    }

    /// The next request the model was sent, as its user messages joined.
    fn asked(&self) -> String {
        user_texts(
            &self
                .seen
                .recv_timeout(WAIT)
                .expect("no model request arrived"),
        )
    }
}

/// The binary under test, with the home and the model every process here shares.
fn medha(home: &Path, provider: &Provider) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_medha"));
    command
        .env("MEDHA_HOME", home)
        .env("MEDHA_BASE_URL", &provider.url)
        .env("MEDHA_MODEL", "test-model")
        .env("MEDHA_API_KEY", SECRET)
        .env("MEDHA_PROTOCOL", "open-ai-chat")
        .env("MEDHA_TOKEN_ACCOUNTING", "adaptive")
        .env("MEDHA_CATALOGUE_OFFLINE", "1")
        // These tests read the log, so what is written there is theirs to say.
        .env("RUST_LOG", "info")
        // Saved keys go to a file under the home, never to this machine's keychain.
        .env("MEDHA_CRED_STORE", "file");
    command
}

/// The real external ACP adapter, connected to this test's shared backend.
struct EditorProcess {
    child: Child,
    input: Option<std::process::ChildStdin>,
    frames: mpsc::Receiver<Value>,
    heard: Vec<Value>,
    asked: u64,
    session: String,
}
impl EditorProcess {
    fn start(folder: &Path, home: &Path, provider: &Provider, env: &[(&str, &str)]) -> Self {
        Self::start_with(folder, home, provider, env, &[])
    }
    fn start_with(
        folder: &Path,
        home: &Path,
        provider: &Provider,
        env: &[(&str, &str)],
        args: &[&str],
    ) -> Self {
        let mut editor = Self::launch_with(folder, home, provider, env, args);
        let hello = editor.rpc(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{}}),
        );
        assert_eq!(hello["result"]["protocolVersion"], 1, "{hello}");
        let made = editor.rpc("session/new", json!({"cwd":folder,"mcpServers":[]}));
        editor.session = made["result"]["sessionId"]
            .as_str()
            .expect("ACP session id")
            .to_owned();
        editor
    }
    fn launch(folder: &Path, home: &Path, provider: &Provider, env: &[(&str, &str)]) -> Self {
        Self::launch_with(folder, home, provider, env, &[])
    }
    fn launch_with(
        folder: &Path,
        home: &Path,
        provider: &Provider,
        env: &[(&str, &str)],
        args: &[&str],
    ) -> Self {
        let mut child = medha(home, provider)
            .arg("--acp")
            .args(args)
            .envs(env.iter().copied())
            .current_dir(folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, frames) = mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                let frame: Value = serde_json::from_str(&line).expect("ACP JSON frame");
                if sender.send(frame).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input: Some(input),
            frames,
            heard: Vec::new(),
            asked: 0,
            session: String::new(),
        }
    }
    fn frame(&mut self) -> Value {
        let frame = self
            .frames
            .recv_timeout(WAIT)
            .unwrap_or_else(|e| panic!("ACP went quiet: {e}; {:?}", self.heard));
        self.heard.push(frame.clone());
        frame
    }
    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.asked += 1;
        writeln!(
            self.input.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0","id":self.asked,"method":method,"params":params})
        )
        .unwrap();
        self.asked
    }
    fn result(&mut self, id: u64) -> Value {
        if let Some(frame) = self.heard.iter().find(|frame| frame["id"] == id) {
            return frame.clone();
        }
        loop {
            let frame = self.frame();
            if frame["id"] == id {
                return frame;
            }
        }
    }
    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.result(id)
    }
    fn disconnect(mut self) {
        drop(self.input.take());
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "ACP failed on stdin EOF: {status}");
                break;
            }
            assert!(Instant::now() < deadline, "ACP did not exit on stdin EOF");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn ask(&mut self, method: &str, params: Value) -> Value {
        let (method, mut params) = match method {
            "session.settings" => ("_medha/session.settings", json!({})),
            "session.configure" => ("_medha/session.configure", json!({"change":params})),
            "message.send" => (
                "session/prompt",
                json!({"prompt":[{"type":"text","text":params["content"]}]}),
            ),
            other => (other, params),
        };
        params["sessionId"] = json!(self.session);
        self.rpc(method, params)
    }
}
impl Drop for EditorProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What a chat answered, whichever way it was reached: its result, or its error.
fn outcome(reply: &Value) -> Value {
    match reply.get("error") {
        Some(error) => json!({"error": error["message"]}),
        None => reply["result"].clone(),
    }
}

struct Backend {
    child: Child,
    home: PathBuf,
}

impl Backend {
    /// A name given no value is taken out of the backend's environment.
    fn start(home: &Path, provider: &Provider, env: &[(&str, &str)]) -> Self {
        let mut command = medha(home, provider);
        for (name, value) in env {
            match value.is_empty() {
                true => command.env_remove(name),
                false => command.env(name, value),
            };
        }
        let child = command
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            child,
            home: home.to_path_buf(),
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.home.join("serve").join(name)
    }

    /// Stop the backend the way a person or a service manager does, so its chats end in order.
    #[cfg(unix)]
    fn stop_in_order(mut self) {
        // SAFETY: kill takes integers; the pid is this test's own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + WAIT;
        while self.child.try_wait().ok().flatten().is_none() {
            assert!(
                Instant::now() < deadline,
                "the backend did not stop on SIGTERM"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    async fn connect(&self) -> Client {
        let deadline = Instant::now() + WAIT;
        loop {
            let found = (
                std::fs::read_to_string(self.file("address")),
                std::fs::read_to_string(self.file("token")),
            );
            if let (Ok(address), Ok(token)) = found
                && let Ok(stream) = wire::connect(&address).await
                // A restarting backend may replace a stale token after we read it.
                && let Ok(client) = Client::meet(stream, &token).await
            {
                return client;
            }
            assert!(Instant::now() < deadline, "the backend never authenticated");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Client {
    reader: BufReader<Box<dyn AsyncRead + Unpin + Send>>,
    writer: Box<dyn AsyncWrite + Unpin + Send>,
    events: std::collections::VecDeque<Value>,
    /// Every frame this client was ever sent, as text.
    heard: String,
    asked: u64,
}

const ROLES: wire::Roles = wire::Roles {
    host: "backend",
    guest: "client",
};

#[cfg(unix)]
struct TerminalClient {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    output: Arc<Mutex<test_support::TerminalCapture>>,
}

#[cfg(unix)]
impl TerminalClient {
    fn start(world: &World, folder: &Path) -> Self {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 40,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_medha"));
        command.cwd(folder);
        command.env("TERM", "xterm-256color");
        command.env("MEDHA_HOME", world.home());
        command.env("MEDHA_BASE_URL", &world.provider.url);
        command.env("MEDHA_MODEL", "test-model");
        command.env("MEDHA_API_KEY", SECRET);
        command.env("MEDHA_PROTOCOL", "open-ai-chat");
        command.env("MEDHA_CRED_STORE", "file");
        command.env("MEDHA_CATALOGUE_OFFLINE", "1");
        command.env("MEDHA_MODE", "careful");
        command.env("RUST_LOG", "info");
        let child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let writer = pair.master.take_writer().unwrap();
        let mut reader = pair.master.try_clone_reader().unwrap();
        let output = Arc::new(Mutex::new(test_support::TerminalCapture::new(40, 120)));
        let captured = output.clone();
        std::thread::spawn(move || {
            let mut bytes = [0u8; 8192];
            while let Ok(count) = reader.read(&mut bytes) {
                if count == 0 {
                    break;
                }
                captured.lock().unwrap().record(&bytes[..count]);
            }
        });
        Self {
            child,
            master: pair.master,
            writer,
            output,
        }
    }

    fn type_text(&mut self, text: &str) {
        self.writer.write_all(text.as_bytes()).unwrap();
        self.writer.flush().unwrap();
    }

    fn asked(&mut self, provider: &Provider) -> String {
        let request = provider.seen.recv_timeout(WAIT).unwrap_or_else(|error| {
            panic!(
                "no terminal model request arrived: {error}; child: {:?}; {}",
                self.child.try_wait(),
                self.output.lock().unwrap().evidence()
            )
        });
        user_texts(&request)
    }

    /// The composer prompt only shows once the terminal has settled its turn, so Enter starts a new one.
    fn until_idle(&mut self) {
        self.until("Ask medha");
    }

    fn until(&mut self, marker: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let output = self.output.lock().unwrap();
            if output.contains(marker) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "terminal never drew {marker:?}; {}",
                output.evidence()
            );
            drop(output);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn exit(&mut self) {
        self.type_text("\x04");
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "terminal failed: {status:?}");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "terminal did not exit after Ctrl-D"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        self.until("\x1b[?1049l");
    }
}

#[cfg(unix)]
impl Drop for TerminalClient {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            // Only the exact process started by this fixture.
            if let Some(pid) = self.child.process_id() {
                // SAFETY: kill takes integers, and the unreaped fixture child owns this PID, so it cannot be reused.
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
            } else {
                let _ = self.child.kill();
            }
            let _ = self.child.wait();
        }
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_terminal_and_another_client_share_one_chat_and_survive_viewer_exit() {
    let world = World::new();
    let folder = world.folder("terminal");
    let backend = world.backend();
    let mut viewer = backend.connect().await;
    let mut terminal = TerminalClient::start(&world, &folder);
    terminal.until("test-model");
    let listed = viewer.ask("session.list", None, json!({})).await;
    let live: Vec<_> = listed["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|chat| chat["about"]["folder"] == json!(folder))
        .collect();
    assert_eq!(live.len(), 1, "{listed}");
    let session = live[0]["session"].as_str().unwrap().to_string();
    let attached = viewer
        .ask("session.attach", Some(&session), json!({"after":0}))
        .await;
    assert_eq!(attached["result"]["gap"], false);
    let settings = viewer
        .ask("session.settings", Some(&session), json!({}))
        .await;
    assert_eq!(settings["result"]["mode"], "careful");

    terminal.type_text("FROM_TUI\r");
    assert!(terminal.asked(&world.provider).contains("FROM_TUI"));
    viewer.until(|frame| kind(frame, "turn.done")).await;
    terminal.until("echo: FROM_TUI");
    viewer.send(&session, "FROM_OTHER_VIEWER").await;
    assert!(world.provider.asked().contains("FROM_OTHER_VIEWER"));
    viewer.until(|frame| kind(frame, "turn.done")).await;
    terminal.until("echo: FROM_OTHER_VIEWER");

    // Resize the actual PTY and use a control while attached to an active turn.
    terminal.output.lock().unwrap().resize(24, 80);
    terminal
        .master
        .resize(portable_pty::PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    terminal.until_idle();
    terminal.type_text("HOLD terminal cancellation\r");
    assert!(
        terminal
            .asked(&world.provider)
            .contains("HOLD terminal cancellation")
    );
    viewer.until(|frame| kind(frame, "turn.started")).await;
    // The other viewer can see the turn before the terminal has consumed it.
    terminal.until("thinking");
    terminal.type_text("\x1b");
    viewer.until(|frame| kind(frame, "turn.cancelled")).await;
    world.provider.release.send(()).unwrap();
    terminal.exit();

    // Closing a terminal detaches its viewer; the other viewer remains usable.
    let settings = viewer
        .ask("session.settings", Some(&session), json!({}))
        .await;
    assert!(settings.get("error").is_none(), "{settings}");
    let status = viewer.ask("backend.status", None, json!({})).await;
    assert_eq!(status["result"]["chats"], 1);
}

impl Client {
    async fn meet<S: AsyncRead + AsyncWrite + Send + 'static>(
        stream: S,
        token: &str,
    ) -> Result<Self, wire::Refusal> {
        let (read, write) = tokio::io::split(stream);
        let mut reader: BufReader<Box<dyn AsyncRead + Unpin + Send>> =
            BufReader::new(Box::new(read));
        let mut writer: Box<dyn AsyncWrite + Unpin + Send> = Box::new(write);
        let welcome = wire::greet(&mut reader, &mut writer, token, ROLES).await?;
        assert_eq!(welcome["result"]["protocol"], 1);
        Ok(Self {
            reader,
            writer,
            events: Default::default(),
            heard: String::new(),
            asked: 0,
        })
    }

    /// The next frame in the order it arrived: one set aside while an answer
    /// was awaited comes before anything still on the wire.
    async fn next(&mut self) -> Value {
        match self.events.pop_front() {
            Some(frame) => frame,
            None => self.frame().await,
        }
    }

    async fn frame(&mut self) -> Value {
        loop {
            let frame = tokio::time::timeout(WAIT, wire::read_frame(&mut self.reader))
                .await
                .unwrap_or_else(|error| {
                    panic!("the backend went quiet: {error}; heard: {}", self.heard)
                })
                .expect("the backend closed the connection");
            self.heard.push_str(&frame.to_string());
            // Every app is told when a folder's chats change; these tests watch one chat.
            if frame["method"] != "chats.changed" {
                return frame;
            }
        }
    }

    async fn ask(&mut self, method: &str, session: Option<&str>, params: Value) -> Value {
        self.asked += 1;
        let id = self.asked;
        let mut request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Some(session) = session {
            request["session"] = json!(session);
        }
        assert!(wire::write_frame(&mut self.writer, &request).await);
        loop {
            let frame = self.frame().await;
            if frame["id"] == json!(id) {
                return frame;
            }
            self.events.push_back(frame);
        }
    }

    /// The next frame a chat wrote, with its number.
    async fn event(&mut self) -> (u64, Value) {
        let frame = self.next().await;
        assert_eq!(frame["method"], "session.event", "{frame}");
        (
            frame["params"]["seq"].as_u64().unwrap(),
            frame["params"]["frame"].clone(),
        )
    }

    async fn until(&mut self, wanted: impl Fn(&Value) -> bool) -> (u64, Value) {
        loop {
            let (seq, frame) = self.event().await;
            if wanted(&frame) {
                return (seq, frame);
            }
        }
    }

    async fn create(&mut self, folder: &Path, resume: Option<&str>) -> Value {
        let mut params = json!({"folder": folder});
        if let Some(id) = resume {
            params["resume"] = json!(id);
        }
        self.ask("session.create", None, params).await
    }

    async fn open(&mut self, folder: &Path) -> String {
        let made = self.create(folder, None).await;
        let session = made["result"]["session"]
            .as_str()
            .unwrap_or_else(|| panic!("no chat was created: {made}"))
            .to_string();
        let attached = self
            .ask("session.attach", Some(&session), json!({"after": 0}))
            .await;
        assert_eq!(attached["result"]["gap"], false, "{attached}");
        session
    }

    async fn send(&mut self, session: &str, content: &str) -> Value {
        self.ask("message.send", Some(session), json!({"content": content}))
            .await
    }

    /// The same request the desktop service takes, asked of the backend about `folder`.
    async fn about(&mut self, folder: &Path, mut request: Value) -> Result<Value, String> {
        self.asked += 1;
        let id = self.asked;
        request["id"] = json!(id);
        request["folder"] = json!(folder);
        assert!(wire::write_frame(&mut self.writer, &request).await);
        loop {
            let frame = self.frame().await;
            if frame["id"] != json!(id) {
                self.events.push_back(frame);
                continue;
            }
            return match frame["error"]["message"].as_str() {
                Some(error) => Err(error.to_string()),
                None => Ok(frame["result"].clone()),
            };
        }
    }
}

/// Help or a typo must never leave a backend running behind the terminal.
#[test]
fn serve_arguments_never_start_a_backend() {
    for (args, succeeds) in [(["serve", "--help"], true), (["serve", "--bogus"], false)] {
        let home = tempfile::tempdir().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_medha"))
            .args(args)
            .env("MEDHA_HOME", home.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                panic!("`medha {}` started a backend", args.join(" "));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(status.success(), succeeds, "{args:?}");
        assert!(!home.path().join("serve").join("address").exists());
    }
}

fn kind(frame: &Value, wanted: &str) -> bool {
    frame["params"]["kind"] == wanted
}

#[tokio::test]
async fn a_live_snapshot_covers_its_events_and_a_delayed_steer_never_becomes_a_new_turn() {
    let world = World::new();
    let backend = Backend::start(&world.home(), &world.provider, &[]);
    let mut client = backend.connect().await;
    let session = client.open(&world.folder("presentation")).await;
    let admitted = client
        .ask(
            "message.send",
            Some(&session),
            json!({"content": "HOLD snapshot", "intent": {"kind": "start"}}),
        )
        .await;
    assert_eq!(admitted["result"]["turn"], 1);
    assert!(world.provider.asked().contains("HOLD snapshot"));
    let first = client
        .ask("session.presentation", Some(&session), json!({}))
        .await;
    let snapshot: protocol::PresentationSnapshot =
        serde_json::from_value(first["result"].clone()).unwrap();
    assert!(snapshot.running);
    assert_eq!(snapshot.turn, 1);
    assert_eq!(snapshot.conversation, session);
    assert_eq!(snapshot.items.iter().filter(|item| matches!(item, protocol::PresentationItem::User { text, .. } if text == "HOLD snapshot")).count(), 1);
    let cursor = snapshot.cursor.unwrap();
    assert!(cursor.after > 0);

    let mut viewer = backend.connect().await;
    let attached = viewer
        .ask(
            "session.attach",
            Some(&session),
            json!({"stream": cursor.stream, "after": cursor.after}),
        )
        .await;
    assert_eq!(attached["result"]["gap"], false);
    assert_eq!(attached["result"]["replayed"], 0);
    let dialect = viewer
        .ask("initialize", Some(&session), json!({"protocolVersion": 1}))
        .await;
    assert!(dialect.get("error").is_some());
    let stale = viewer
        .ask(
            "message.send",
            Some(&session),
            json!({"content": "stale", "intent": {"kind": "steer", "turn": 0}}),
        )
        .await;
    assert!(stale.get("error").is_some());
    let queued = viewer
        .ask(
            "message.send",
            Some(&session),
            json!({"content": "keep this text", "intent": {"kind": "steer", "turn": 1}}),
        )
        .await;
    assert_eq!(queued["result"]["steered"], true);
    let waiting = viewer
        .ask("session.presentation", Some(&session), json!({}))
        .await;
    assert_eq!(
        waiting["result"]["pending_steers"],
        json!(["keep this text"])
    );
    viewer.ask("cancel", Some(&session), json!({})).await;
    client.until(|frame| kind(frame, "message.returned")).await;
    client.until(|frame| kind(frame, "turn.cancelled")).await;
    let late = viewer
        .ask(
            "message.send",
            Some(&session),
            json!({"content": "never auto restart", "intent": {"kind": "steer", "turn": 1}}),
        )
        .await;
    assert!(late.get("error").is_some());
    assert!(
        world
            .provider
            .seen
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );
    let settled = viewer
        .ask("session.presentation", Some(&session), json!({}))
        .await;
    assert_eq!(settled["result"]["running"], false);
    assert_eq!(settled["result"]["pending_steers"], json!([]));
    world.provider.release.send(()).unwrap();
}

/// A healthy reader must not lose its chat merely because requests arrive
/// faster than synchronous notifications can be written to the chat pipe.
#[tokio::test]
async fn settings_burst_is_backpressured_and_keeps_the_chat_alive() {
    let world = World::new();
    let backend = Backend::start(&world.home(), &world.provider, &[]);
    let mut client = backend.connect().await;
    let session = client.open(&world.folder("burst")).await;
    let first = client.asked + 1;
    let count = 3000;
    let writer = &mut client.writer;
    let reader = &mut client.reader;
    let sending = async {
        for id in first..first + count {
            let frame = json!({"jsonrpc": "2.0", "id": id, "session": session,
                "method": "session.settings", "params": {}});
            assert!(wire::write_frame(writer, &frame).await);
        }
    };
    let receiving = async {
        let mut replies = std::collections::HashSet::new();
        while replies.len() < count as usize {
            let frame = wire::read_frame(reader).await.unwrap();
            assert_ne!(
                frame["method"], "session.ended",
                "chat ended during burst: {frame}"
            );
            if let Some(id) = frame["id"]
                .as_u64()
                .filter(|id| (first..first + count).contains(id))
            {
                assert!(replies.insert(id), "duplicate reply for {id}");
                // Bounded admission may refuse a request, but cannot lose it.
                assert!(frame.get("result").is_some() || frame.get("error").is_some());
            }
        }
    };
    tokio::time::timeout(WAIT, async {
        tokio::join!(sending, receiving);
    })
    .await
    .expect("the burst lost a reply");
    client.asked += count;
    assert!(
        client
            .ask("session.settings", Some(&session), json!({}))
            .await
            .get("result")
            .is_some()
    );
}

#[tokio::test]
async fn idle_exit_waits_for_clients_and_recovers_a_stale_address() {
    let world = World::new();
    let mut backend = Backend::start(
        &world.home(),
        &world.provider,
        &[("MEDHA_SERVE_IDLE_SECONDS", "1")],
    );
    let mut client = backend.connect().await;
    let hello = client.ask("hello", None, json!({})).await;
    assert_eq!(hello["result"]["build"], wire::BUILD_ID);
    assert!(
        hello["result"]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cap| cap == "lifecycle")
    );
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(
        backend.child.try_wait().unwrap().is_none(),
        "connected clients keep the backend alive"
    );
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if let Some(status) = backend.child.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < deadline, "idle backend did not exit");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!backend.file("address").exists());
    // A crash can leave both discovery files and a socket behind. Only the
    // singleton holder clears/replaces them before publishing new discovery.
    let next = Backend::start(&world.home(), &world.provider, &[]);
    let mut next = next;
    let _ = next.connect().await;
    next.child.kill().unwrap();
    next.child.wait().unwrap();
    assert!(next.file("address").exists());
    let replacement = Backend::start(&world.home(), &world.provider, &[]);
    let mut client = replacement.connect().await;
    assert!(
        client
            .ask("hello", None, json!({}))
            .await
            .get("result")
            .is_some()
    );
}

#[tokio::test]
async fn upgrade_refuses_active_work_and_an_idle_upgrade_exits() {
    let world = World::new();
    let mut backend = Backend::start(&world.home(), &world.provider, &[]);
    let mut client = backend.connect().await;
    let session = client.open(&world.folder("upgrade")).await;
    let reply = client
        .ask(
            "backend.prepare_upgrade",
            None,
            json!({"build": wire::BUILD_ID}),
        )
        .await;
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("active"),
        "{reply}"
    );
    assert!(
        client
            .ask("session.settings", Some(&session), json!({}))
            .await
            .get("result")
            .is_some()
    );
    let closing = client.ask("session.close", Some(&session), json!({})).await;
    let closing: protocol::Closing = serde_json::from_value(closing["result"].clone()).unwrap();
    assert!(closing.closing);
    let deadline = Instant::now() + Duration::from_secs(4);
    while !client.ask("session.list", None, json!({})).await["result"]["sessions"]
        .as_array()
        .unwrap()
        .is_empty()
    {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let frame = json!({"id": 999, "method": "backend.prepare_upgrade", "params": {"build": wire::BUILD_ID}});
    assert!(wire::write_frame(&mut client.writer, &frame).await);
    let reply = tokio::time::timeout(Duration::from_secs(2), wire::read_frame(&mut client.reader))
        .await
        .unwrap();
    if let Some(reply) = reply {
        assert!(reply.get("error").is_none(), "{reply}");
    }
    let deadline = Instant::now() + Duration::from_secs(6);
    while backend.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "upgrade failed to exit");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn cli_and_backend_cannot_own_the_same_chat_and_a_crash_releases_ownership() {
    let world = World::new();
    let folder = world.folder("lease");
    let backend = Backend::start(&world.home(), &world.provider, &[]);
    let mut client = backend.connect().await;
    let session = client.open(&folder).await;
    client.send(&session, "seed the lease history").await;
    client.until(|frame| kind(frame, "turn.done")).await;
    let refused = medha(&world.home(), &world.provider)
        .args(["--resume", &session, "direct lease probe"])
        .current_dir(&folder)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("already open"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    client.ask("session.close", Some(&session), json!({})).await;
    let deadline = Instant::now() + Duration::from_secs(4);
    while !client.ask("session.list", None, json!({})).await["result"]["sessions"]
        .as_array()
        .unwrap()
        .is_empty()
    {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // One-shot execution deliberately stays in-process and uses the same
    // durable lease. ACP now attaches to the backend instead of competing.
    struct DirectOwner(Child);
    impl Drop for DirectOwner {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut own = DirectOwner(
        medha(&world.home(), &world.provider)
            .args(["--resume", &session, "HOLD direct owner"])
            .current_dir(&folder)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    loop {
        if world.provider.asked().contains("HOLD direct owner") {
            break;
        }
    }
    let refused = client.create(&folder, Some(&session)).await;
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("already open"),
        "{refused}"
    );
    own.0.kill().unwrap();
    own.0.wait().unwrap();
    let _ = world.provider.release.send(());
    let resumed = client.create(&folder, Some(&session)).await;
    assert_eq!(resumed["result"]["session"], session, "{resumed}");
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_shutdown_waits_for_blocked_owned_work_and_keeps_the_singleton() {
    use std::os::fd::AsRawFd;
    let world = World::new();
    let mut backend = Backend::start(
        &world.home(),
        &world.provider,
        &[("TOKIO_WORKER_THREADS", "1")],
    );
    let mut client = backend.connect().await;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(world.home().join("credentials.lock"))
        .unwrap();
    // SAFETY: `lock` stays open for the call, so its fd is valid; flock takes integers.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    std::fs::write(
        world.home().join("config.toml"),
        "[mcp.blocked]\nurl=\"http://127.0.0.1:9/mcp\"\ntrust=\"trusted\"\nauth=\"bearer\"\n",
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(
        client
            .ask("hello", None, json!({}))
            .await
            .get("result")
            .is_some()
    );
    // SAFETY: kill takes integers, and the backend child is still unreaped, so its PID is its own.
    unsafe {
        libc::kill(backend.child.id() as libc::pid_t, libc::SIGTERM);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        backend.child.try_wait().unwrap().is_none(),
        "the blocked watcher must remain accounted for"
    );
    let replacement = medha(&world.home(), &world.provider)
        .arg("serve")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        !replacement.status.success(),
        "a replacement acquired ownership while the old work was still alive"
    );
    assert!(String::from_utf8_lossy(&replacement.stderr).contains("already running"));
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if let Some(status) = backend.child.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "MCP shutdown left the process alive past the hard drain bound"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    drop(lock);
}

struct World {
    root: tempfile::TempDir,
    provider: Provider,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gemini_reasoning_choices_and_model_switches_are_shared_between_viewers() {
    let world = World::new();
    let folder = world.folder("gemini-settings");
    // The catalogue belongs to this backend's MEDHA_HOME, even when the OS
    // home is different (Windows does not resolve it from HOME/USERPROFILE).
    let os_home = world.root.path().join("os-home");
    std::fs::create_dir_all(&os_home).unwrap();
    std::fs::create_dir_all(world.home()).unwrap();
    let fetched = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let snapshot = json!({"schema_version":4,"fetched_at_unix":fetched,"entries":{
        "google/gemini-3.8-flash":{"reasoning_efforts":["low","medium","high"]},
        "google/gemini-fixture-only":{"reasoning_efforts":["low","high"]}
    }});
    std::fs::write(
        world.home().join("models_dev_cache.json"),
        snapshot.to_string(),
    )
    .unwrap();
    let os_home = os_home.to_str().unwrap();
    let backend = world.backend_in(&[
        ("HOME", os_home),
        ("USERPROFILE", os_home),
        ("MEDHA_BASE_URL", ""),
        ("MEDHA_API_KEY", ""),
        ("MEDHA_MODEL", ""),
        ("MEDHA_PROTOCOL", ""),
    ]);
    let mut first = backend.connect().await;
    for (name, model, default) in [
        ("flash6", "gemini-3.6-flash", true),
        ("flash8", "gemini-3.8-flash", false),
        ("catalogue", "gemini-fixture-only", false),
    ] {
        first
            .about(
                &folder,
                json!({"method":"settings.model.save","params":{
                    "name":name,"default":default,"key":SECRET,
                    "profile":{"protocol":"gemini-interactions","provider_id":"google","base_url":world.provider.url,
                        "model":model,"auth":"x-goog-api-key","max_ctx":128000,"reasoning":"effort"}
                }}),
            )
            .await
            .expect("save isolated Gemini profile");
    }
    let chat = first.open(&folder).await;
    let initial = first.ask("session.settings", Some(&chat), json!({})).await;
    assert_eq!(initial["result"]["model"], "gemini-3.6-flash", "{initial}");
    assert_eq!(
        initial["result"]["efforts"],
        json!(["minimal", "low", "medium", "high"])
    );
    let minimal = first
        .ask(
            "session.configure",
            Some(&chat),
            json!({"effort":"minimal"}),
        )
        .await;
    assert_eq!(minimal["result"]["effort"], "minimal", "{minimal}");

    let mut second = backend.connect().await;
    let attached = second
        .ask("session.attach", Some(&chat), json!({"after":0}))
        .await;
    assert_eq!(attached["result"]["gap"], false);
    let switched = first
        .ask(
            "session.configure",
            Some(&chat),
            json!({"profile":"flash8"}),
        )
        .await;
    assert_eq!(
        switched["result"]["model"], "gemini-3.8-flash",
        "{switched}"
    );
    assert_eq!(switched["result"]["effort"], "auto");
    assert_eq!(switched["result"]["reasoning"], "auto");
    assert_eq!(
        switched["result"]["efforts"],
        json!(["low", "medium", "high"])
    );
    let (_, notification) = second
        .until(|frame| {
            frame["method"] == "settings" && frame["params"]["model"] == "gemini-3.8-flash"
        })
        .await;
    assert_eq!(notification["params"], switched["result"]);
    let refused = second
        .ask(
            "session.configure",
            Some(&chat),
            json!({"effort":"minimal"}),
        )
        .await;
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not supported"),
        "{refused}"
    );
    let high = second
        .ask("session.configure", Some(&chat), json!({"effort":"high"}))
        .await;
    assert_eq!(high["result"]["effort"], "high", "{high}");
    let observed = first.ask("session.settings", Some(&chat), json!({})).await;
    assert_eq!(observed["result"], high["result"]);

    // A model absent from bundled corrections uses the exact catalogue effort
    // list on switching, and again when a new chat starts with that default.
    let custom = first
        .ask(
            "session.configure",
            Some(&chat),
            json!({"profile":"catalogue"}),
        )
        .await;
    assert_eq!(
        custom["result"]["efforts"],
        json!(["low", "high"]),
        "{custom}"
    );
    first
        .about(
            &folder,
            json!({"method":"settings.model.default","params":{"name":"catalogue"}}),
        )
        .await
        .unwrap();
    let new_chat = first.open(&folder).await;
    let new_settings = first
        .ask("session.settings", Some(&new_chat), json!({}))
        .await;
    assert_eq!(
        new_settings["result"]["model"], "gemini-fixture-only",
        "{new_settings}"
    );
    assert_eq!(new_settings["result"]["efforts"], json!(["low", "high"]));
    assert!(
        world.provider.seen.try_recv().is_err(),
        "settings made an inference call"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn typed_application_resources_preserve_credentials_and_reject_stale_grants() {
    use protocol::{ChangeResource, ReadResource, ResourceResult};
    let world = World::new();
    let folder = world.folder("typed-features");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let change = ChangeResource::SaveModel(protocol::ModelDraft {
        provider_id: None,
        auth: None,
        connection: Default::default(),
        name: Some("saved".into()),
        protocol: protocol::ModelProtocol::OpenAiChat,
        base_url: world.provider.url.clone(),
        model: "test-model".into(),
        context_limit: Some(128000),
        key: Some(protocol::Secret("sk-zz-saved".into())),
        allow_other_provider: false,
    });
    let reply = client
        .about(
            &folder,
            json!({"method":"application.resources.change", "params":change}),
        )
        .await
        .unwrap();
    let saved: ResourceResult = serde_json::from_value(reply).unwrap();
    assert!(
        matches!(saved, ResourceResult::ModelSaved { catalogue, .. } if catalogue.profiles.iter().any(|profile| profile.name == "saved" && profile.key_present && profile.requires_key))
    );

    let mut startup = protocol::StartupOptions {
        model: Some("saved".into()),
        model_env: protocol::ModelOverrides {
            api_key: Some("sk-zz-client".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let refused = client
        .ask(
            "session.create",
            None,
            json!({"folder":folder,"startup":startup}),
        )
        .await;
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("MEDHA_BASE_URL")
    );
    assert!(!refused.to_string().contains("sk-zz-client"));
    startup.model_env.base_url = Some(world.provider.url.clone());
    let made = client
        .ask(
            "session.create",
            None,
            json!({"folder":folder,"startup":startup}),
        )
        .await;
    let chat = made["result"]["session"]
        .as_str()
        .expect("chat starts")
        .to_owned();
    client
        .ask("session.attach", Some(&chat), json!({"after":0}))
        .await;
    let bootstrap = client
        .ask(
            "session.inspect",
            Some(&chat),
            json!(protocol::SessionRead::Bootstrap),
        )
        .await;
    let decoded: protocol::SessionResult =
        serde_json::from_value(bootstrap["result"].clone()).unwrap();
    assert!(
        matches!(decoded, protocol::SessionResult::Bootstrap(protocol::Bootstrap { tools, .. }) if tools.iter().any(|tool| tool.name == "shell.exec" && !tool.icon.is_empty()))
    );

    // Switching a saved profile keeps this caller's override, even though the
    // daemon was started with a different dummy API key.
    let switched = client
        .ask(
            "session.configure",
            Some(&chat),
            json!(protocol::Configure::Profile("saved".into())),
        )
        .await;
    assert!(switched.get("result").is_some(), "{switched}");
    client.send(&chat, "caller key").await;
    let request = world.provider.seen.recv_timeout(WAIT).unwrap();
    assert_eq!(request["_test_authorization"], "bearer sk-zz-client");
    client.until(|frame| kind(frame, "turn.done")).await;

    let activated = client
        .ask(
            "session.profile.saved",
            Some(&chat),
            json!(protocol::ActivateSavedProfile {
                profile: "saved".into()
            }),
        )
        .await;
    assert!(activated.get("result").is_some(), "{activated}");
    client.send(&chat, "saved key").await;
    let request = world.provider.seen.recv_timeout(WAIT).unwrap();
    assert_eq!(request["_test_authorization"], "bearer sk-zz-saved");
    client.until(|frame| kind(frame, "turn.done")).await;

    // A local source is resolved in the caller's folder, not the daemon CWD.
    let package = folder.join("package");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(package.join("plugin.toml"), "schema_version = 1\nid = \"dev.medha.typed\"\nname = \"Typed\"\nversion = \"0.1.0\"\nmedha = \">=0.1.0, <0.2.0\"\n[[components]]\nkind = \"action\"\nid = \"review\"\ntitle = \"Review\"\ndescription = \"Review\"\nprompt = \"Review $ARGUMENTS\"\n").unwrap();
    let installed = client.about(&folder, json!({"method":"application.resources.change", "params":ChangeResource::InstallPlugin { source: "./package".into() }})).await.unwrap();
    assert!(
        matches!(serde_json::from_value::<ResourceResult>(installed).unwrap(), ResourceResult::PluginInstalled { id } if id == "dev.medha.typed")
    );
    let listed = client
        .ask(
            "session.resources",
            Some(&chat),
            json!(protocol::ChatResource(ReadResource::Plugins)),
        )
        .await;
    let ResourceResult::Plugins(list) = serde_json::from_value(listed["result"].clone()).unwrap()
    else {
        panic!("{listed}")
    };
    let plugin = list
        .plugins
        .iter()
        .find(|plugin| plugin.id == "dev.medha.typed")
        .unwrap();
    let enable = |hash: String| ChangeResource::EnablePlugin {
        id: plugin.id.clone(),
        scope: plugin.scope,
        hash,
        grant: plugin.grant.clone().unwrap(),
    };
    assert!(
        client
            .about(
                &folder,
                json!({"method":"application.resources.change", "params":enable("stale".into())})
            )
            .await
            .is_err()
    );
    client
        .about(
            &folder,
            json!({"method":"application.resources.change", "params":enable(plugin.hash.clone())}),
        )
        .await
        .unwrap();
    client
        .ask("extensions.reload", Some(&chat), json!({}))
        .await;
    let expanded = client
        .ask(
            "application.command.expand",
            Some(&chat),
            json!(protocol::ExpandCommand {
                typed: "/review changes".into()
            }),
        )
        .await;
    let expanded: protocol::ExpandedCommand =
        serde_json::from_value(expanded["result"].clone()).unwrap();
    assert_eq!(expanded.prompt, "Review changes");
    client.about(&folder, json!({"method":"application.resources.change", "params":ChangeResource::DisablePlugin { id: plugin.id.clone(), scope: plugin.scope }})).await.unwrap();
    client
        .ask("extensions.reload", Some(&chat), json!({}))
        .await;
    let refused = client
        .ask(
            "application.command.expand",
            Some(&chat),
            json!({"typed":"/review changes"}),
        )
        .await;
    assert!(refused.get("error").is_some());
    for key in [SECRET, "sk-zz-client", "sk-zz-saved"] {
        assert!(!client.heard.contains(key), "credential reached a viewer");
    }
}

impl World {
    fn new() -> Self {
        Self {
            root: tempfile::Builder::new().prefix("ms").tempdir().unwrap(),
            provider: Provider::start(),
        }
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn folder(&self, name: &str) -> PathBuf {
        let folder = self.root.path().join(name);
        std::fs::create_dir_all(&folder).unwrap();
        folder.canonicalize().unwrap()
    }

    fn backend(&self) -> Backend {
        self.backend_in(&[])
    }

    /// A backend whose own environment asks something of every chat it starts.
    fn backend_in(&self, env: &[(&str, &str)]) -> Backend {
        std::fs::create_dir_all(self.home()).unwrap();
        Backend::start(&self.home(), &self.provider, env)
    }
}

#[cfg(unix)]
fn resident_mb(pid: u32) -> u64 {
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .unwrap()
        / 1024
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ten_chats_in_one_process_answer_their_own_clients_and_leak_no_key() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folders = [world.folder("one"), world.folder("two")];

    let mut chats = Vec::new();
    for n in 0..10 {
        chats.push(client.open(&folders[n % 2]).await);
    }
    for (n, chat) in chats.iter().enumerate() {
        let sent = client.send(chat, &format!("from chat {n}")).await;
        assert_eq!(sent["result"]["accepted"], true, "{sent}");
    }
    let mut done = std::collections::HashSet::new();
    let mut replies = std::collections::HashMap::<String, String>::new();
    while done.len() < chats.len() {
        let frame = client.next().await;
        let (chat, said) = (
            frame["params"]["session"].as_str(),
            &frame["params"]["frame"],
        );
        let Some(chat) = chat.map(str::to_owned) else {
            continue;
        };
        if kind(said, "model.text") {
            let delta = said["params"]["delta"].as_str().unwrap_or_default();
            replies.entry(chat).or_default().push_str(delta);
        } else if kind(said, "turn.done") {
            done.insert(chat);
        }
    }
    for (n, chat) in chats.iter().enumerate() {
        assert_eq!(
            replies[chat],
            format!("echo: from chat {n}"),
            "a reply crossed chats"
        );
    }
    let mut asked: Vec<String> = (0..10).map(|_| world.provider.asked()).collect();
    asked.sort();
    let expected: Vec<String> = (0..10).map(|n| format!("\"from chat {n}\"")).collect();
    assert_eq!(
        asked, expected,
        "each chat asked the model its own message, once"
    );

    let listed = client.ask("session.list", None, json!({})).await;
    assert_eq!(listed["result"]["sessions"].as_array().unwrap().len(), 10);
    #[cfg(unix)]
    {
        let used = resident_mb(backend.child.id());
        assert!(used < 250, "ten chats took {used} MB");
    }

    // A client that arrives late is replayed the chat from its start.
    let mut late = backend.connect().await;
    let attached = late
        .ask("session.attach", Some(&chats[0]), json!({"after": 0}))
        .await;
    assert_eq!(attached["result"]["gap"], false);
    assert_eq!(late.event().await.1["method"], "ready");
    late.until(|frame| kind(frame, "turn.done")).await;

    let log: String = std::fs::read_dir(world.home().join("logs"))
        .unwrap()
        .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
        .collect();
    assert!(log.contains("medha session start"), "the log was not found");
    for (what, text) in [
        ("a client", &client.heard),
        ("a late client", &late.heard),
        ("the log", &log),
    ] {
        assert!(!text.contains(SECRET), "the key reached {what}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_provider_setup_is_offline_capable_pins_credentials_and_tests_before_saving() {
    let world = World::new();
    let folder = world.folder("providers");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let catalogue = client
        .about(
            &folder,
            json!({"method":"application.providers","params":{}}),
        )
        .await
        .unwrap();
    let catalogue: protocol::ProviderCatalogue = serde_json::from_value(catalogue).unwrap();
    assert!(catalogue.providers.len() >= 220);
    assert_eq!(catalogue.revision.len(), 64);
    assert!(
        catalogue
            .providers
            .iter()
            .any(|p| p.id == "anthropic" && !p.available && p.unavailable_reason.is_some())
    );
    let config_before =
        std::fs::read_to_string(world.home().join("config.toml")).unwrap_or_default();
    let invalid = client.about(&folder, json!({"method":"application.providers.resolve","params":{"provider_id":"cloudflare-workers-ai","parameters":{"CLOUDFLARE_ACCOUNT_ID":"../other"}}})).await;
    assert!(invalid.is_err());
    let deployment: protocol::ModelDeployment = serde_json::from_value(client.about(&folder, json!({"method":"application.providers.resolve","params":{"provider_id":"cloudflare-workers-ai","parameters":{"CLOUDFLARE_ACCOUNT_ID":"my-account"}}})).await.unwrap()).unwrap();
    assert_eq!(
        deployment.base_url,
        "https://api.cloudflare.com/client/v4/accounts/my-account/ai/v1"
    );
    assert_eq!(
        std::fs::read_to_string(world.home().join("config.toml")).unwrap_or_default(),
        config_before,
        "reading/resolving metadata must not rewrite saved endpoints"
    );
    let certificate = folder.join("company.pem");
    std::fs::write(
        &certificate,
        include_str!("../../providers/src/test_tls/ca.pem"),
    )
    .unwrap();
    let mut draft = protocol::ModelDraft {
        provider_id: Some("fixture".into()),
        auth: Some(protocol::ModelAuth::Bearer),
        connection: protocol::ModelConnection {
            headers: [("x-company".into(), "tenant-a".into())].into(),
            ca_cert_file: Some(certificate.to_string_lossy().into_owned()),
            proxy: Some(world.provider.url.clone()),
        },
        name: Some("new-provider".into()),
        protocol: protocol::ModelProtocol::OpenAiChat,
        base_url: "http://deployment.invalid/v1".into(),
        model: "fixture-model".into(),
        context_limit: Some(8000),
        key: None,
        allow_other_provider: false,
    };
    let missing_key = client
        .about(
            &folder,
            json!({"method":"application.models.test","params":{"draft":draft}}),
        )
        .await;
    assert!(
        missing_key.unwrap_err().contains("API key is required"),
        "an ambient daemon key cannot authorize setup"
    );
    assert!(world.provider.seen.try_recv().is_err());
    draft.key = Some(protocol::Secret("dummy-setup-only".into()));
    let tested: protocol::ModelTestResult = serde_json::from_value(
        client
            .about(
                &folder,
                json!({"method":"application.models.test","params":{"draft":draft}}),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(tested.text.status, protocol::ModelTestStatus::Passed);
    assert_eq!(tested.streaming.status, protocol::ModelTestStatus::Passed);
    assert_eq!(
        tested.tools.status,
        protocol::ModelTestStatus::Passed,
        "{}",
        tested.tools.message
    );
    for _ in 0..4 {
        let request = world.provider.seen.recv_timeout(WAIT).unwrap();
        assert_eq!(request["_test_authorization"], "bearer dummy-setup-only");
        assert_eq!(request["_test_company"], "tenant-a");
    }
    let credentials_before =
        std::fs::read_to_string(world.home().join("credentials.toml")).unwrap_or_default();
    assert!(
        !credentials_before.contains("dummy-setup-only"),
        "Test alone does not save a key"
    );
    client.about(&folder, json!({"method":"application.resources.change","params":protocol::ChangeResource::SaveModel(draft.clone())})).await.unwrap();
    let models: protocol::ResourceResult = serde_json::from_value(
        client
            .about(
                &folder,
                json!({"method":"application.resources","params":protocol::ReadResource::Models}),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    let protocol::ResourceResult::Models(models) = models else {
        panic!("missing models")
    };
    assert_eq!(
        models
            .profiles
            .iter()
            .find(|p| p.name == "new-provider")
            .unwrap()
            .connection,
        draft.connection
    );
    draft.key = None;
    let discovery = json!({"protocol":"open-ai-chat","base_url":draft.base_url,"auth":"bearer","key":"","headers":draft.connection.headers,"ca_cert_file":draft.connection.ca_cert_file,"proxy":draft.connection.proxy});
    let discovered: protocol::ModelListing = serde_json::from_value(
        client
            .about(
                &folder,
                json!({"method":"application.models.discover","params":discovery}),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        discovered.models[0].id, "test-model",
        "the exact saved deployment key is reusable"
    );
    assert_eq!(discovered.unverified, None, "the server itself listed it");
    let mut invalid = discovery.clone();
    invalid["ca_cert_file"] = json!(folder.join("missing.pem"));
    assert!(
        client
            .about(
                &folder,
                json!({"method":"application.models.discover","params":invalid})
            )
            .await
            .is_err(),
        "discovery ignored the saved CA file"
    );
    // A save against a damaged credential file must preserve both keys and config.
    let credential_path = world.home().join("credentials.toml");
    let original_keys = std::fs::read(&credential_path).unwrap();
    let original_config = std::fs::read(world.home().join("config.toml")).unwrap();
    let damaged = b"[keys]\nold = \"dummy-secret-in-broken-toml\"\nbroken = [";
    std::fs::write(&credential_path, damaged).unwrap();
    let refused = client.about(&folder, json!({"method":"settings.model.save","params":{"name":"must-not-save","profile":{"protocol":"open-ai-chat","base_url":draft.base_url,"model":"other"},"key":"dummy-new-key"}})).await.unwrap_err();
    assert!(refused.contains("Could not parse saved keys"));
    assert!(!refused.contains("dummy-secret-in-broken-toml"));
    assert_eq!(std::fs::read(&credential_path).unwrap(), damaged);
    assert_eq!(
        std::fs::read(world.home().join("config.toml")).unwrap(),
        original_config
    );
    std::fs::remove_file(&credential_path).unwrap();
    std::fs::create_dir(&credential_path).unwrap();
    assert!(client.about(&folder, json!({"method":"settings.model.save","params":{"name":"must-not-save","profile":{"protocol":"open-ai-chat","base_url":draft.base_url,"model":"other"},"key":"dummy-new-key"}})).await.is_err());
    assert!(credential_path.is_dir());
    std::fs::remove_dir(&credential_path).unwrap();
    std::fs::write(&credential_path, original_keys).unwrap();
    draft.base_url.push_str("/another-account");
    assert!(
        client
            .about(
                &folder,
                json!({"method":"application.models.test","params":{"draft":draft}})
            )
            .await
            .unwrap_err()
            .contains("API key is required")
    );
    let refreshed = client
        .about(
            &folder,
            json!({"method":"application.providers.refresh","params":{}}),
        )
        .await
        .unwrap_err();
    assert!(refreshed.contains("OFFLINE"));
    let after = client
        .about(
            &folder,
            json!({"method":"application.providers","params":{}}),
        )
        .await
        .unwrap();
    assert_eq!(after["revision"], catalogue.revision);
    assert!(
        !client.heard.contains("dummy-setup-only"),
        "replies contain no saved secret"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_sent_mid_turn_is_steered_whichever_client_sends_it() {
    let world = World::new();
    let backend = world.backend();
    let (mut first, mut second) = (backend.connect().await, backend.connect().await);
    let chat = first.open(&world.folder("w")).await;
    second.ask("session.attach", Some(&chat), json!({})).await;

    first.send(&chat, "HOLD the first task").await;
    assert_eq!(world.provider.asked(), "\"HOLD the first task\"");

    let steered = second.send(&chat, "and this, from the other window").await;
    assert_eq!(
        steered["result"],
        json!({"accepted": true, "steered": true, "turn": 1})
    );
    let image = json!({"content": "look", "images": [{"path": "/nowhere.png"}]});
    let refused = second.ask("message.send", Some(&chat), image).await;
    assert!(refused["error"].is_object(), "{refused}");
    assert!(
        world
            .provider
            .seen
            .recv_timeout(Duration::from_millis(500))
            .is_err(),
        "a second turn started beside the running one"
    );

    world.provider.release.send(()).unwrap();
    let next = world.provider.asked();
    assert!(
        next.contains("HOLD the first task") && next.contains("and this, from the other window"),
        "the steered message joined the same conversation: {next}"
    );
    world.provider.release.send(()).unwrap();
    for client in [&mut first, &mut second] {
        client.until(|frame| kind(frame, "turn.done")).await;
    }
}

/// A file a command made is an output of the reply that names it; a file the
/// reply only mentions, made before the run, is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_shows_the_files_its_run_made_and_only_those() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("named");
    std::fs::write(folder.join("old.png"), b"made earlier").unwrap();
    std::fs::File::options()
        .write(true)
        .open(folder.join("old.png"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    let chat = client.open(&folder).await;

    client
        .send(
            &chat,
            "RUN `touch chart.png` then show `chart.png` beside `old.png`",
        )
        .await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let allowed = client
        .ask(
            "approval.respond",
            Some(&chat),
            json!({"gate_id": approval["params"]["gate_id"], "approve": true}),
        )
        .await;
    assert_eq!(allowed["result"]["accepted"], true, "{allowed}");
    client.until(|frame| kind(frame, "turn.done")).await;

    let list = json!({"method":"application.artifacts","params":{"session_id":chat}});
    let listed = client.about(&folder, list).await.unwrap();
    let files: Vec<_> = listed["revisions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|record| record["path"].is_string())
        .collect();
    assert_eq!(files.len(), 1, "{listed}");
    let made = folder.canonicalize().unwrap().join("chart.png");
    assert_eq!(files[0]["path"], json!(made.to_string_lossy()));
    assert_eq!(files[0]["kind"], "image");
    assert!(files[0].get("snapshot").is_none(), "no copy is kept");
}

/// A written page is saved once, in its write's own result: reading it back
/// gives exactly what was written, its stylesheet is listed by path for the
/// window to read, and nothing is copied into the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_written_page_is_read_back_from_its_write_and_never_copied() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("written");
    std::fs::write(folder.join("site.css"), "h1{color:blue}").unwrap();
    let chat = client.open(&folder).await;
    let page = "<html><head><link rel=stylesheet href=site.css></head><h1>one</h1></html>";
    client
        .send(&chat, &format!("WRITE index.html\n{page}"))
        .await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let allowed = client
        .ask(
            "approval.respond",
            Some(&chat),
            json!({"gate_id": approval["params"]["gate_id"], "approve": true}),
        )
        .await;
    assert_eq!(allowed["result"]["accepted"], true, "{allowed}");
    client.until(|frame| kind(frame, "turn.done")).await;
    // The model reads that the page was written, not the page again.
    let _call = world.provider.seen.recv_timeout(WAIT).unwrap();
    let after = world.provider.seen.recv_timeout(WAIT).unwrap();
    let result = after["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap_or_default().to_owned())
        .unwrap_or_default();
    assert_eq!(
        result,
        format!("Wrote index.html (1 lines, {} bytes).", page.len())
    );

    let list = json!({"method":"application.artifacts","params":{"session_id":chat}});
    let listed = client.about(&folder, list).await.unwrap();
    let saved = &listed["revisions"][0];
    assert_eq!(saved["kind"], "page", "{listed}");
    let assets = &saved["snapshot"]["assets"];
    assert_eq!(assets[0]["path"], "site.css", "{saved}");
    assert!(
        assets[0].get("hash").is_none(),
        "the stylesheet is not copied"
    );
    let revision = saved["revision_id"].as_str().unwrap();
    let read = json!({"method":"application.artifacts.read","params":{"session_id":chat,"revision_id":revision,"asset":null}});
    let bytes = client.about(&folder, read).await.unwrap();
    use base64::Engine;
    let text = base64::engine::general_purpose::STANDARD
        .decode(bytes["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(text, page.as_bytes());

    let stored: Vec<_> = walk(&world.home())
        .into_iter()
        .filter(|path| {
            path.components()
                .any(|part| part.as_os_str() == "artifacts")
                && path.is_file()
        })
        .collect();
    assert!(stored.is_empty(), "nothing was copied: {stored:?}");
}

/// A text-only server refuses an image: the turn and the chat still go on, a
/// second image read is declined up front, and the lesson is kept for later chats.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_text_only_server_never_stops_a_chat_that_meets_an_image() {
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
    let folder = world.folder("textonly");
    std::fs::write(folder.join("dot.png"), PNG).unwrap();
    let chat = client.open(&folder).await;
    let turn = async |client: &mut Client, text: &str| {
        client.send(&chat, text).await;
        let (_, ended) = client
            .until(|frame| kind(frame, "turn.done") || kind(frame, "turn.error"))
            .await;
        assert!(kind(&ended, "turn.done"), "{text}: {ended}");
    };
    let carried_image = |world: &World| {
        let mut any = false;
        while let Ok(request) = world.provider.seen.try_recv() {
            any |= request.to_string().contains("\"image_url\"");
        }
        any
    };

    turn(&mut client, "TEXT_ONLY_SERVER hello").await;
    assert!(!carried_image(&world));
    // The model reads the image; the server refuses it; the turn finishes anyway.
    turn(&mut client, "READ_PATH dot.png").await;
    assert!(carried_image(&world), "the image was tried once");
    // The image is still in the chat's history, and the chat still goes on.
    turn(&mut client, "ok").await;
    assert!(!carried_image(&world), "it is not sent again");
    // Asked again, the read is declined before an image is made.
    client.send(&chat, "READ_PATH dot.png").await;
    let (_, declined) = client.until(|frame| kind(frame, "tool.observation")).await;
    assert_eq!(declined["params"]["ok"], false, "{declined}");
    assert!(
        declined["params"]["payload"]["error"]
            .as_str()
            .is_some_and(|reason| reason.contains("this model cannot read images")),
        "{declined}"
    );
    client.until(|frame| kind(frame, "turn.done")).await;
    assert!(!carried_image(&world));

    let learned = std::fs::read_to_string(world.home().join("learned_models.json")).unwrap();
    assert!(
        learned.contains("test-model") && learned.contains("false"),
        "{learned}"
    );
}

/// A server that reads images refuses one for its size, in words no list has:
/// the image goes smaller, the chat carries on, and the model is known to see.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_image_too_large_for_its_server_is_sent_smaller() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("large");
    // Noise does not compress, so this PNG is as large as its pixels.
    let mut seed = 7u32;
    let pixels: Vec<u8> = (0..1200 * 1200 * 4)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 24) as u8
        })
        .collect();
    let picture = media::from_rgba(1200, 1200, &pixels).unwrap();
    assert!(picture.len() > 4 * 1024 * 1024);
    std::fs::write(folder.join("noise.png"), picture).unwrap();
    let chat = client.open(&folder).await;
    let turn = async |client: &mut Client, text: &str| {
        client.send(&chat, text).await;
        let (_, ended) = client
            .until(|frame| kind(frame, "turn.done") || kind(frame, "turn.error"))
            .await;
        assert!(kind(&ended, "turn.done"), "{text}: {ended}");
    };
    // Whether each request that carried an image was one the server takes.
    let image_requests = |world: &World| {
        let mut taken = Vec::new();
        while let Ok(request) = world.provider.seen.try_recv() {
            let raw = request.to_string();
            if raw.contains("\"image_url\"") {
                taken.push(raw.len() <= SERVER_SIZE_LIMIT);
            }
        }
        taken
    };

    turn(&mut client, "SIZE_LIMIT_SERVER hello").await;
    turn(&mut client, "READ_PATH noise.png").await;
    // A tool's image is kept small for the conversation, so the server never refuses it.
    assert_eq!(image_requests(&world), [true], "sent small, never refused");
    turn(&mut client, "ok").await;
    assert_eq!(image_requests(&world), [true]);

    let learned = std::fs::read_to_string(world.home().join("learned_models.json")).unwrap();
    assert!(
        learned.contains("test-model") && learned.contains("true"),
        "a model that took an image is remembered as one that sees: {learned}"
    );
}

/// A message typed in Plan mode reaches the model with the plan instruction,
/// and a person reads only what they typed: in the chat, its title and rewind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plan_instruction_reaches_the_model_and_nowhere_a_person_reads() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("planned");
    let chat = client.open(&folder).await;
    let plan = json!({"mode": "plan"});
    client.ask("session.configure", Some(&chat), plan).await;
    client.send(&chat, "fix the login bug").await;
    client.until(|frame| kind(frame, "turn.done")).await;

    let asked = world.provider.seen.recv_timeout(WAIT).unwrap();
    let told = user_texts(&asked);
    assert!(
        told.contains("Plan mode is active") && told.contains("fix the login bug"),
        "{told}"
    );

    let rewind = client
        .ask("session.rewind.points", Some(&chat), json!({}))
        .await;
    assert_eq!(
        rewind["result"]["points"][0]["text"], "fix the login bug",
        "{rewind}"
    );
    let listed = json!({"method": "sessions.list"});
    let listed = client.about(&folder, listed).await.unwrap().to_string();
    assert!(listed.contains("fix the login bug"), "{listed}");
    assert!(!listed.contains("Plan mode is active"), "{listed}");
    // The test server echoes what it was sent, so only the person's line is checked.
    let events = json!({"method": "sessions.events", "session_id": chat});
    let events = client.about(&folder, events).await.unwrap();
    let typed: Vec<_> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["kind"] == "user")
        .map(|event| event["text"].as_str().unwrap())
        .collect();
    assert_eq!(typed, ["fix the login bug"]);
}

/// A background command returns at once with its id, and its end reaches the model on its own, starting a turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_background_command_returns_at_once_and_its_end_reaches_the_model() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("background");
    let chat = client.open(&folder).await;
    client
        .send(
            &chat,
            "BACKGROUND `sleep 2; echo finished-work; echo made > made.txt`",
        )
        .await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let gate = json!({"gate_id": approval["params"]["gate_id"], "approve": true});
    client.ask("approval.respond", Some(&chat), gate).await;
    let (_, observed) = client.until(|frame| kind(frame, "tool.observation")).await;
    assert_eq!(
        observed["params"]["payload"]["status"], "running",
        "{observed}"
    );
    assert!(
        observed["params"]["payload"]["task_id"].is_string(),
        "{observed}"
    );
    assert!(
        !folder.join("made.txt").exists(),
        "the call returned before the command ended"
    );
    client.until(|frame| kind(frame, "turn.done")).await;
    // Nobody sends another message: the end itself starts the next turn.
    client.until(|frame| kind(frame, "turn.done")).await;
    assert!(folder.join("made.txt").exists());
    let last = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .last()
        .unwrap();
    let raw = last["messages"].to_string();
    assert!(raw.contains("[background command"), "{raw}");
    assert!(
        raw.contains("exit code 0") && raw.contains("finished-work"),
        "{raw}"
    );
}

/// Everything the model was sent while one scripted message ran, with approvals answered.
async fn scripted(client: &mut Client, world: &World, chat: &str, lines: &[String]) -> String {
    client
        .send(chat, &format!("SCRIPT\n{}", lines.join("\n")))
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
        .last()
        .unwrap()["messages"]
        .to_string()
}

/// A Medha home reached through a symlink, as macOS's `/var` and `/tmp` are, still lets a write replace a file.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_home_behind_a_symlink_still_lets_a_write_replace_a_file() {
    let world = World::new();
    std::fs::create_dir_all(world.home()).unwrap();
    let linked = world.root.path().join("linked-home");
    std::os::unix::fs::symlink(world.home(), &linked).unwrap();
    let backend = Backend::start(&linked, &world.provider, &[]);
    let mut client = backend.connect().await;
    let folder = world.folder("project");
    std::fs::write(folder.join("a.txt"), "a0\n").unwrap();
    let chat = client.open(&folder).await;
    let edit = json!({"path": "a.txt", "content": "a1\n"});
    let raw = scripted(
        &mut client,
        &world,
        &chat,
        &[
            format!("read {}", json!({"path": "a.txt"})),
            format!("write {edit}"),
        ],
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(folder.join("a.txt")).unwrap(),
        "a1\n",
        "{raw}"
    );
}

/// Backups leave out what a tool can rebuild, by what the folder is and not only by its name.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backup_leaves_out_rebuildable_folders_and_keeps_a_folder_merely_named_target() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("backup");
    let blob = "rebuildable".repeat(100_000);
    for dir in [
        "node_modules/pkg",
        "target/debug",
        ".venv/lib",
        "docs/target",
    ] {
        std::fs::create_dir_all(folder.join(dir)).unwrap();
    }
    std::fs::write(
        folder.join("target/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    std::fs::write(folder.join(".venv/pyvenv.cfg"), "home = /usr\n").unwrap();
    std::fs::write(folder.join("node_modules/pkg/blob"), &blob).unwrap();
    std::fs::write(folder.join("target/debug/blob"), &blob).unwrap();
    std::fs::write(folder.join(".venv/lib/blob"), &blob).unwrap();
    std::fs::write(folder.join("docs/target/mine-kept.txt"), "my own words").unwrap();
    std::fs::write(folder.join("src.txt"), "before").unwrap();
    let chat = client.open(&folder).await;
    let command = json!({"command": "echo after > src.txt; echo after > docs/target/mine-kept.txt", "network": false});
    scripted(
        &mut client,
        &world,
        &chat,
        &[format!("shell_exec {command}")],
    )
    .await;
    fn stored(dir: &Path, found: &mut Vec<(u64, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                stored(&path, found);
            } else if path.to_string_lossy().contains("command-snapshots") {
                let bytes = std::fs::read(&path).unwrap_or_default();
                found.push((bytes.len() as u64, bytes));
            }
        }
    }
    let mut copies = Vec::new();
    stored(&world.home(), &mut copies);
    assert!(
        copies.iter().any(|(_, bytes)| bytes == b"my own words"),
        "a folder merely named target is still backed up"
    );
    let largest = copies.iter().map(|(size, _)| *size).max().unwrap_or(0);
    assert!(
        largest < blob.len() as u64,
        "a rebuildable file was copied ({largest} bytes)"
    );
}

/// A value deep inside a very long line can be found and read, not only its first bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_value_deep_in_a_long_line_is_found_and_read() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("long-line");
    let line = format!("{}VALUE-HERE{}", "x".repeat(3_000), "y".repeat(57_000));
    std::fs::write(folder.join("long.txt"), format!("{line}\nneedle\n")).unwrap();
    std::fs::write(folder.join("note.md"), "a needle\nand a needle\n").unwrap();
    std::fs::write(folder.join("odd.txt"), "the text a.b(c itself\n").unwrap();
    std::fs::write(folder.join(".secretly-hidden.txt"), "hidden-word\n").unwrap();
    let chat = client.open(&folder).await;
    let raw = scripted(
        &mut client,
        &world,
        &chat,
        &[
            format!("read {}", json!({"path": "long.txt"})),
            format!("grep {}", json!({"pattern": "VALUE-HERE"})),
            format!(
                "read {}",
                json!({"path": "long.txt", "offset": 1, "column": 3_001})
            ),
            format!(
                "read {}",
                json!({"path": "long.txt", "offset": 1, "column": 59_990})
            ),
            format!(
                "grep {}",
                json!({"pattern": "needle", "output_mode": "count"})
            ),
            format!(
                "grep {}",
                json!({"pattern": "needle", "output_mode": "files", "glob": "*.md"})
            ),
            format!("grep {}", json!({"pattern": "a.b(c", "literal": true})),
            format!("grep {}", json!({"pattern": "hidden-word", "hidden": true})),
        ],
    )
    .await;
    assert!(
        raw.contains("column=2001"),
        "a cut line says how to go on: {raw}"
    );
    // The search shows the match itself and where it is; the column read shows it again.
    assert!(raw.contains("long.txt:1 column 3001:"), "{raw}");
    assert!(raw.matches("VALUE-HERE").count() >= 3, "{raw}");
    assert!(
        raw.contains("yyyyyyyyyy") && raw.contains("end of line"),
        "{raw}"
    );
    assert!(raw.contains("note.md") && raw.contains("long.txt"), "{raw}");
    assert!(raw.contains("the text a.b(c itself"), "{raw}");
    assert!(raw.contains(".secretly-hidden.txt"), "{raw}");
    assert!(raw.contains("note.md: 2"), "{raw}");
    // Plain lines, not one JSON object per hit: the same facts cost fewer tokens.
    assert!(raw.contains("odd.txt:1: the text"), "{raw}");
}

/// A stored result can be searched by the path its note names, and a hit says which line to read from.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stored_result_can_be_searched_and_read_from_the_hit() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("stored");
    let chat = client.open(&folder).await;
    let big = json!({"command": "seq 100000 160000", "network": false});
    let first = scripted(&mut client, &world, &chat, &[format!("shell_exec {big}")]).await;
    assert!(
        first.contains("search it"),
        "the note offers a search: {first}"
    );
    let path = first
        .split("read path=\\\"")
        .nth(1)
        .and_then(|rest| rest.split("\\\"").next())
        .unwrap_or_else(|| panic!("no stored path: {first}"))
        .to_owned();
    let raw = scripted(
        &mut client,
        &world,
        &chat,
        &[format!(
            "grep {}",
            json!({"pattern": "^131337$", "path": path})
        )],
    )
    .await;
    assert!(!raw.contains("131338"), "only the hit is shown: {raw}");
    let line: u64 = raw
        .split(": 131337")
        .nth(1)
        .and(raw.split(": 131337").next())
        .and_then(|before| before.rsplit(':').next())
        .and_then(|digits| digits.parse().ok())
        .unwrap_or_else(|| panic!("a hit gives its line: {raw}"));
    // Reading from that line lands on the hit: it and the next line come back, nothing before it.
    let read = json!({"path": path, "offset": line, "limit": 2});
    let raw = scripted(&mut client, &world, &chat, &[format!("read {read}")]).await;
    assert!(raw.contains("131337") && raw.contains("131338"), "{raw}");
    assert!(!raw.contains("131336"), "{raw}");
}

/// Starts a chat, leaves one background command running, then kills the backend outright.
async fn crash_with_a_command_running(world: &World, folder: &Path, command: &str) -> String {
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(folder).await;
    client.send(&chat, &format!("BACKGROUND `{command}`")).await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let gate = json!({"gate_id": approval["params"]["gate_id"], "approve": true});
    client.ask("approval.respond", Some(&chat), gate).await;
    client.until(|frame| kind(frame, "turn.done")).await;
    chat
}

async fn reopen(backend: &Backend, folder: &Path, chat: &str) -> Client {
    let mut client = backend.connect().await;
    let resumed = client.create(folder, Some(chat)).await;
    let head = resumed["result"]["head"].as_u64().unwrap();
    client
        .ask("session.attach", Some(chat), json!({"after": head}))
        .await;
    client
}

#[cfg(unix)]
fn process_alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[cfg(windows)]
fn process_alive(pid: &str) -> bool {
    let listed = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {}", pid.trim()), "/NH"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&listed.stdout)
        .split_whitespace()
        .any(|word| word == pid.trim())
}

/// The process Medha recorded for a command it left running, as the operating system numbers it.
fn recorded_pid(world: &World, chat: &str, task: &str) -> String {
    let record = std::fs::read(task_records(world, chat).join(format!("{task}.json"))).unwrap();
    serde_json::from_slice::<Value>(&record).unwrap()["pid"].to_string()
}

/// The chat's folder of records for commands left running.
fn task_records(world: &World, chat: &str) -> PathBuf {
    fn find(dir: &Path, chat: &str) -> Option<PathBuf> {
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if path.ends_with(format!("tasks/{chat}")) {
                return Some(path);
            }
            if let Some(found) = find(&path, chat) {
                return Some(found);
            }
        }
        None
    }
    find(&world.home(), chat).expect("the chat has a records folder")
}

/// A command found again after a crash can still be stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_found_after_a_crash_can_be_stopped() {
    let world = World::new();
    let folder = world.folder("found-stop");
    let chat = crash_with_a_command_running(&world, &folder, "sleep 987").await;
    let pid = recorded_pid(&world, &chat, "t1");
    assert!(process_alive(&pid), "the crash left it running");
    let backend = world.backend();
    let mut client = reopen(&backend, &folder, &chat).await;
    let stop = json!({"op": "kill", "task_id": "t1"});
    scripted(
        &mut client,
        &world,
        &chat,
        &[format!("task_control {stop}")],
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while process_alive(&pid) {
        assert!(Instant::now() < deadline, "the stop did not reach it");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A number now used by another process is never adopted or signalled, and the chat hears it stopped.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reused_process_number_is_left_alone() {
    let world = World::new();
    let folder = world.folder("reused");
    let chat = crash_with_a_command_running(&world, &folder, "exec sleep 1").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut stranger = Command::new("sleep").arg("60").spawn().unwrap();
    let record = json!({
        "id": "t1",
        "command": "the old command",
        "pid": stranger.id(),
        "started": "a start time that is not this process's",
        "intent_id": "old-call",
    });
    std::fs::write(
        task_records(&world, &chat).join("t1.json"),
        record.to_string(),
    )
    .unwrap();
    while world.provider.seen.try_recv().is_ok() {}
    let backend = world.backend();
    let mut client = reopen(&backend, &folder, &chat).await;
    // The note is filed moments after the chat opens; it reaches the model with the next message.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let stop = json!({"op": "kill", "task_id": "t1"});
    let raw = scripted(
        &mut client,
        &world,
        &chat,
        &[format!("task_control {stop}")],
    )
    .await;
    assert!(raw.contains("not running any more"), "{raw}");
    assert!(
        stranger.try_wait().unwrap().is_none(),
        "someone else's process was killed"
    );
    stranger.kill().unwrap();
    stranger.wait().unwrap();
}

/// Rewind after a restart still undoes what the command wrote, from the backup taken at its start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rewind_after_a_crash_undoes_what_a_found_command_wrote() {
    let world = World::new();
    let folder = world.folder("found-rewind");
    std::fs::write(folder.join("note.txt"), "original\n").unwrap();
    let chat =
        crash_with_a_command_running(&world, &folder, "sleep 6; echo changed > note.txt").await;
    let backend = world.backend();
    let mut client = reopen(&backend, &folder, &chat).await;
    client.until(|frame| kind(frame, "turn.done")).await;
    assert_eq!(
        std::fs::read_to_string(folder.join("note.txt")).unwrap(),
        "changed\n"
    );
    let points = client
        .ask("session.rewind.points", Some(&chat), json!({}))
        .await;
    let at = points["result"]["points"][0]["id"].clone();
    let rewound = client
        .ask(
            "session.rewind",
            Some(&chat),
            json!({"at": at, "scope": "both"}),
        )
        .await;
    assert!(rewound.get("error").is_none(), "{rewound}");
    assert_eq!(
        std::fs::read_to_string(folder.join("note.txt")).unwrap(),
        "original\n"
    );
}

/// A command printing without end cannot fill the disk, and its last line still arrives.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_huge_background_output_stays_within_its_file_cap() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("huge-file");
    let chat = client.open(&folder).await;
    client
        .send(
            &chat,
            "BACKGROUND `head -c 100000000 /dev/zero | tr '\\0' x; echo; touch printed; sleep 8; echo last-$((1+1))`",
        )
        .await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let gate = json!({"gate_id": approval["params"]["gate_id"], "approve": true});
    client.ask("approval.respond", Some(&chat), gate).await;
    client.until(|frame| kind(frame, "turn.done")).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !folder.join("printed").exists() {
        assert!(
            Instant::now() < deadline,
            "the command never finished printing"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // A writer can outrun the reader for a moment; once read past the cap the file restarts.
    let out = task_records(&world, &chat).join("t1.out");
    let size = || std::fs::metadata(&out).map_or(0, |meta| meta.len());
    let deadline = Instant::now() + Duration::from_secs(20);
    while size() > 70_000_000 {
        assert!(
            Instant::now() < deadline,
            "the file stayed at {} bytes",
            size()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    client.until(|frame| kind(frame, "turn.done")).await;
    let raw = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .last()
        .unwrap()["messages"]
        .to_string();
    assert!(raw.contains("last-2"), "the end still arrives");
    // Kept after the end for the model to read, and still within its cap.
    let kept = task_records(&world, &chat).join("t1.out");
    assert!(kept.exists(), "the file went when the command ended");
    assert!(std::fs::metadata(&kept).unwrap().len() <= 70_000_000);
}

/// Runs one reporting background command to its end and returns the request its end started.
#[cfg(unix)]
async fn reported_end(folder: &str, lock: Option<&str>, command: &str) -> String {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder(folder);
    if let Some(lock) = lock {
        std::fs::write(folder.join("medha.lock"), lock).unwrap();
    }
    let chat = client.open(&folder).await;
    let args =
        json!({"command": command, "network": false, "background": true, "notify_every": 60});
    scripted(&mut client, &world, &chat, &[format!("shell_exec {args}")]).await;
    tokio::time::sleep(Duration::from_secs(50)).await;
    client.until(|frame| kind(frame, "turn.done")).await;
    std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .last()
        .unwrap()["messages"]
        .to_string()
}

/// With one wake left, progress does not spend it and is replaced by the end, which uses it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn progress_leaves_the_last_wake_for_the_end() {
    let raw = reported_end(
        "chatty",
        Some("[budget]\nbackground_wakes = 1\n"),
        "echo a-$((1+1)); sleep 64; echo b-$((1+2))",
    )
    .await;
    assert!(!raw.contains("still running"), "{raw}");
    assert!(
        raw.contains("exit code 0") && raw.contains("a-2") && raw.contains("b-3"),
        "{raw}"
    );
}

/// A quiet interval sends no note, so the first turn it starts is its end.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quiet_background_work_sends_no_progress_note() {
    let raw = reported_end("quiet", None, "sleep 64; echo q-$((3+4))").await;
    assert!(!raw.contains("still running"), "{raw}");
    assert!(raw.contains("exit code 0") && raw.contains("q-7"), "{raw}");
}

/// A backend killed outright: the command works on, and the next backend reports its output and its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_outlives_a_crashed_backend_and_its_end_still_reaches_the_model() {
    let world = World::new();
    let folder = world.folder("crash");
    let chat = {
        let backend = world.backend();
        let mut client = backend.connect().await;
        let chat = client.open(&folder).await;
        // Printed values the command text does not contain, so only real output can match.
        client
            .send(
                &chat,
                "BACKGROUND `echo before-$((1+1)); sleep 8; echo after-$((2+1)); echo made > made.txt`",
            )
            .await;
        let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
        let gate = json!({"gate_id": approval["params"]["gate_id"], "approve": true});
        client.ask("approval.respond", Some(&chat), gate).await;
        client.until(|frame| kind(frame, "turn.done")).await;
        chat
    };
    let backend = world.backend();
    let mut client = backend.connect().await;
    let resumed = client.create(&folder, Some(&chat)).await;
    let head = resumed["result"]["head"].as_u64().unwrap();
    client
        .ask("session.attach", Some(&chat), json!({"after": head}))
        .await;
    // Nobody sends a message: the end itself starts the turn.
    client.until(|frame| kind(frame, "turn.done")).await;
    assert!(folder.join("made.txt").exists());
    let raw = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .last()
        .unwrap()["messages"]
        .to_string();
    assert!(raw.contains("exit code unknown"), "{raw}");
    assert!(raw.contains("before-2") && raw.contains("after-3"), "{raw}");
}

/// A backend asked to stop leaves nothing running, and the model hears so with the next message.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_normal_stop_ends_the_command_and_the_reopened_chat_is_told() {
    let world = World::new();
    let folder = world.folder("stop");
    let chat = {
        let mut backend = world.backend();
        let mut client = backend.connect().await;
        let chat = client.open(&folder).await;
        client
            .send(&chat, "BACKGROUND `echo $$ > pid.txt; exec sleep 987`")
            .await;
        let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
        let gate = json!({"gate_id": approval["params"]["gate_id"], "approve": true});
        client.ask("approval.respond", Some(&chat), gate).await;
        client.until(|frame| kind(frame, "turn.done")).await;
        while !folder.join("pid.txt").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let stopped = Command::new("kill")
            .args(["-TERM", &backend.child.id().to_string()])
            .status()
            .unwrap();
        assert!(stopped.success());
        backend.child.wait().unwrap();
        chat
    };
    let pid = std::fs::read_to_string(folder.join("pid.txt")).unwrap();
    let alive = || {
        Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive() {
        assert!(
            Instant::now() < deadline,
            "the command outlived a normal stop"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    while world.provider.seen.try_recv().is_ok() {}
    assert!(
        task_records(&world, &chat).join("t1.json").is_file(),
        "a normal stop must leave the command's record for the reopened chat"
    );
    let backend = world.backend();
    let mut client = backend.connect().await;
    let resumed = client.create(&folder, Some(&chat)).await;
    let head = resumed["result"]["head"].as_u64().unwrap();
    client
        .ask("session.attach", Some(&chat), json!({"after": head}))
        .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        world.provider.seen.try_recv().is_err(),
        "reopening a chat must not start a paid turn"
    );
    client.send(&chat, "go on").await;
    client.until(|frame| kind(frame, "turn.done")).await;
    let raw = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .next()
        .unwrap()["messages"]
        .to_string();
    assert!(raw.contains("not running any more"), "{raw}");
}

/// A long job asked to report on the way wakes the model with what it printed, then its end still does.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_background_command_reports_its_progress_and_still_its_end() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("progress");
    let chat = client.open(&folder).await;
    let start = json!({
        // Printed values the command text does not contain, so only real output can match.
        "command": "while [ ! -f progress.ready ]; do sleep 0.05; done; echo first-$((1+1)); sleep 66; echo last-$((2+1))",
        "network": false,
        "background": true,
        "notify_every": 1,
    });
    client
        .send(&chat, &format!("SCRIPT\nshell_exec {start}"))
        .await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let gate = json!({"gate_id": approval["params"]["gate_id"], "approve": true});
    client.ask("approval.respond", Some(&chat), gate).await;
    client.until(|frame| kind(frame, "turn.done")).await;
    // Release output after the initial tool reply has advanced its read cursor.
    std::fs::write(folder.join("progress.ready"), "ready").unwrap();
    // Too small an interval is raised to the minute: the first report comes at 60 s, not after 1 s.
    let started = std::time::Instant::now();
    tokio::time::sleep(Duration::from_secs(50)).await;
    client.until(|frame| kind(frame, "turn.done")).await;
    assert!(started.elapsed().as_secs() >= 55, "{:?}", started.elapsed());
    client.until(|frame| kind(frame, "turn.done")).await;
    // On a busy machine both turns may be in before this reads, so each is found, not assumed to be last.
    let requests: Vec<String> = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .map(|request| request["messages"].to_string())
        .collect();
    let progress = requests
        .iter()
        .position(|raw| raw.contains("still running") && !raw.contains("last-3"));
    let end = requests
        .iter()
        .position(|raw| raw.contains("exit code 0") && raw.contains("last-3"));
    assert!(
        matches!((progress, end), (Some(progress), Some(end)) if progress < end),
        "a progress note with only what was printed so far, then the end: {requests:?}"
    );
    assert!(requests[progress.unwrap()].contains("first-2"));
}

/// `until` returns at a server's ready line, a command past its wait keeps going, and rewind restores what they wrote.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_work_can_be_waited_for_and_rewind_restores_what_it_wrote() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("background-undo");
    std::fs::write(folder.join("note.txt"), "original\n").unwrap();
    let chat = client.open(&folder).await;
    // Each waits for a file the test creates, so the order never depends on how fast the machine is.
    let server = json!({"command": "echo ready-now; while [ ! -e go-server ]; do sleep 0.1; done; echo changed > note.txt", "network": false, "background": true});
    let late = json!({"command": "while [ ! -e go-late ]; do sleep 0.1; done; echo late > late.txt", "network": false, "timeout_s": 1});
    let until = json!({"task_id": "t1", "until": "ready-now"});
    client
        .send(
            &chat,
            &format!("SCRIPT\nshell_exec {server}\ntask_output {until}\nshell_exec {late}"),
        )
        .await;
    let mut seen = String::new();
    let mut results = Vec::new();
    loop {
        let (_, frame) = client
            .until(|frame| {
                frame["method"] == "approval"
                    || kind(frame, "tool.observation")
                    || kind(frame, "turn.done")
            })
            .await;
        if frame["method"] == "approval" {
            let gate = json!({"gate_id": frame["params"]["gate_id"], "approve": true});
            client.ask("approval.respond", Some(&chat), gate).await;
        } else if kind(&frame, "tool.observation") {
            results.push(frame["params"]["payload"].clone());
            if results.len() == 3 {
                std::fs::write(folder.join("go-late"), "").unwrap();
                std::fs::write(folder.join("go-server"), "").unwrap();
            }
        }
        while let Ok(request) = world.provider.seen.try_recv() {
            seen.push_str(&request["messages"].to_string());
        }
        if kind(&frame, "turn.done")
            && seen.contains("[background command t1")
            && seen.contains("[background command t2")
        {
            break;
        }
    }
    assert_eq!(results[0]["status"], "running", "{results:?}");
    // The first return may already have shown it; `until` returns only what is new.
    let shown = format!("{}{}", results[0]["stdout"], results[1]["stdout"]);
    assert!(shown.contains("ready-now"), "{results:?}");
    assert_eq!(
        results[1]["status"], "running",
        "until returned at the ready line: {results:?}"
    );
    assert_eq!(
        results[2]["status"], "running",
        "past its wait it keeps going: {results:?}"
    );
    assert_eq!(
        std::fs::read_to_string(folder.join("note.txt")).unwrap(),
        "changed\n"
    );
    assert_eq!(
        std::fs::read_to_string(folder.join("late.txt")).unwrap(),
        "late\n"
    );

    let points = client
        .ask("session.rewind.points", Some(&chat), json!({}))
        .await;
    let at = points["result"]["points"][0]["id"].clone();
    let rewound = client
        .ask(
            "session.rewind",
            Some(&chat),
            json!({"at": at, "scope": "both"}),
        )
        .await;
    assert!(rewound.get("error").is_none(), "{rewound}");
    assert_eq!(
        std::fs::read_to_string(folder.join("note.txt")).unwrap(),
        "original\n"
    );
    assert!(
        !folder.join("late.txt").exists(),
        "rewind removes what it created"
    );
}

/// Rewind restores a file a command changed, and never deletes one the backup could not copy.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rewind_restores_what_it_copied_and_keeps_what_it_could_not() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("rewind");
    std::fs::write(folder.join("note.txt"), "original\n").unwrap();
    std::fs::write(folder.join("locked.txt"), "locked\n").unwrap();
    std::fs::set_permissions(
        folder.join("locked.txt"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let chat = client.open(&folder).await;
    client
        .send(
            &chat,
            "RUN `chmod 600 locked.txt; echo changed > locked.txt; echo changed > note.txt`",
        )
        .await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let gate = json!({"gate_id": approval["params"]["gate_id"], "approve": true});
    client.ask("approval.respond", Some(&chat), gate).await;
    let (_, observed) = client.until(|frame| kind(frame, "tool.observation")).await;
    let note = observed["params"]["payload"]["backup_note"]
        .as_str()
        .unwrap_or_default();
    assert!(
        note.contains("locked.txt") && !note.contains("note.txt"),
        "{observed}"
    );
    client.until(|frame| kind(frame, "turn.done")).await;
    let points = client
        .ask("session.rewind.points", Some(&chat), json!({}))
        .await;
    let at = points["result"]["points"][0]["id"].clone();
    let rewound = client
        .ask(
            "session.rewind",
            Some(&chat),
            json!({"at": at, "scope": "code"}),
        )
        .await;
    assert!(rewound.get("error").is_none(), "{rewound}");
    assert_eq!(
        std::fs::read_to_string(folder.join("note.txt")).unwrap(),
        "original\n"
    );
    assert_eq!(
        std::fs::read_to_string(folder.join("locked.txt")).unwrap(),
        "changed\n"
    );
}

/// `max_output` limits what the model reads while the person's record keeps it all; endings wake the chat three times.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_model_reads_less_when_it_asks_and_endings_stop_waking_it_after_three() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("limits");
    let chat = client.open(&folder).await;
    let short = json!({"command": "seq 1 500", "network": false, "max_output": 20});
    let mut script = format!("SCRIPT\nshell_exec {short}");
    for task in 1..=4 {
        let wait = format!("while [ ! -e go-{task} ]; do sleep 0.1; done; echo ended-{task}");
        let call = json!({"command": wait, "network": false, "background": true});
        script.push_str(&format!("\nshell_exec {call}"));
    }
    client.send(&chat, &script).await;
    let mut observed = Vec::new();
    loop {
        let (_, frame) = client
            .until(|frame| {
                frame["method"] == "approval"
                    || kind(frame, "tool.observation")
                    || kind(frame, "turn.done")
            })
            .await;
        if frame["method"] == "approval" {
            let gate = json!({"gate_id": frame["params"]["gate_id"], "approve": true});
            client.ask("approval.respond", Some(&chat), gate).await;
        } else if kind(&frame, "tool.observation") {
            observed.push(frame["params"]["payload"].clone());
        } else {
            break;
        }
    }
    assert!(
        observed[0]["stdout"].as_str().unwrap().starts_with("1\n"),
        "{}",
        observed[0]
    );
    let requests: Vec<Value> = std::iter::from_fn(|| world.provider.seen.try_recv().ok()).collect();
    let shown = requests[1]["messages"].to_string();
    assert!(
        shown.contains("500") && !shown.contains("\\n250\\n"),
        "{shown}"
    );
    for task in 1..=3 {
        std::fs::write(folder.join(format!("go-{task}")), "").unwrap();
        client.until(|frame| kind(frame, "turn.done")).await;
    }
    std::fs::write(folder.join("go-4"), "").unwrap();
    while !client
        .heard
        .contains("background endings have started enough turns")
    {
        tokio::time::timeout(WAIT, client.event())
            .await
            .expect("no notice came");
    }
    assert!(
        world
            .provider
            .seen
            .recv_timeout(Duration::from_secs(1))
            .is_ok(),
        "third wake"
    );
    while world.provider.seen.try_recv().is_ok() {}
    client.send(&chat, "go on").await;
    client.until(|frame| kind(frame, "turn.done")).await;
    let last = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .last()
        .unwrap();
    assert!(
        last["messages"].to_string().contains("ended-4"),
        "the held note arrives"
    );
}

/// The person can send a running command to the background: its call returns and the model goes on.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_person_can_send_a_running_command_to_the_background() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("send-back");
    let chat = client.open(&folder).await;
    client
        .send(
            &chat,
            "RUN `touch started; while [ ! -e go ]; do sleep 0.1; done; echo sent-back-done`",
        )
        .await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let gate = json!({"gate_id": approval["params"]["gate_id"], "approve": true});
    client.ask("approval.respond", Some(&chat), gate).await;
    while !folder.join("started").exists() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let sent = client.ask("task.background", Some(&chat), json!({})).await;
    assert_eq!(sent["result"]["accepted"], true, "{sent}");
    let (_, observed) = client.until(|frame| kind(frame, "tool.observation")).await;
    assert_eq!(
        observed["params"]["payload"]["status"], "running",
        "{observed}"
    );
    client.until(|frame| kind(frame, "turn.done")).await;
    std::fs::write(folder.join("go"), "").unwrap();
    client.until(|frame| kind(frame, "turn.done")).await;
    let last = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .last()
        .unwrap();
    assert!(
        last["messages"].to_string().contains("sent-back-done"),
        "{last}"
    );
}

/// On Windows a program reads a typed answer through the console. The script is a file, so any shell passes
/// the command unchanged; an encoded command would be refused as dangerous.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_windows_program_in_a_console_reads_what_is_typed() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("console");
    let chat = client.open(&folder).await;
    std::fs::write(
        folder.join("ask.ps1"),
        "$x = Read-Host 'name'\nWrite-Output \"got-$x\"\n",
    )
    .unwrap();
    let command = "powershell -NoProfile -File ask.ps1";
    let start = json!({"command": command, "network": false, "background": true, "tty": true});
    // Each stage leaves its result in what the test reports: the prompt shows whether the console runs at all.
    let prompt = json!({"task_id": "t1", "until": "name"});
    let typed = json!({"op": "submit", "task_id": "t1", "text": "hello"});
    client
        .send(
            &chat,
            &format!("SCRIPT\nshell_exec {start}\ntask_output {prompt}\ntask_control {typed}"),
        )
        .await;
    let mut seen = String::new();
    loop {
        let (_, frame) = client
            .until(|frame| frame["method"] == "approval" || kind(frame, "turn.done"))
            .await;
        if frame["method"] == "approval" {
            let gate = json!({"gate_id": frame["params"]["gate_id"], "approve": true});
            client.ask("approval.respond", Some(&chat), gate).await;
            continue;
        }
        while let Ok(request) = world.provider.seen.try_recv() {
            seen.push_str(&request["messages"].to_string());
        }
        if seen.contains("[background command t1") {
            break;
        }
    }
    assert!(
        seen.contains("got-hello"),
        "the typed line reached it: {seen}"
    );
}

/// A program that asks its terminal where the cursor is gets an answer instead of waiting for ever.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_asking_its_terminal_a_question_is_answered() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("asks-terminal");
    let chat = client.open(&folder).await;
    // The question is built when it runs, so only real output can contain it.
    let command = "stty raw -echo; printf '\\033[%sn' 6; r=$(dd bs=1 count=6 2>/dev/null); stty sane; echo answered-${#r}";
    let start = json!({"command": command, "network": false, "background": true, "tty": true});
    scripted(&mut client, &world, &chat, &[format!("shell_exec {start}")]).await;
    client.until(|frame| kind(frame, "turn.done")).await;
    let raw = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .last()
        .unwrap()["messages"]
        .to_string();
    assert!(raw.contains("answered-6"), "{raw}");
    assert!(
        !raw.contains("[6n"),
        "the question is not shown to the model: {raw}"
    );
}

/// A program gets a real terminal and a typed answer, and the sandbox still holds inside it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_in_a_terminal_reads_what_is_typed_and_stays_in_the_sandbox() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let root = world.folder("terminal");
    let folder = root.join("work");
    std::fs::create_dir(&folder).unwrap();
    let chat = client.open(&folder).await;
    let command =
        "test -t 0 && echo has-terminal; echo x > ../outside.txt; read answer; echo got-$answer";
    let start = json!({"command": command, "network": false, "background": true, "tty": true});
    let until = json!({"task_id": "t1", "until": "has-terminal"});
    let typed = json!({"op": "submit", "task_id": "t1", "text": "hello"});
    let script = format!("SCRIPT\nshell_exec {start}\ntask_output {until}\ntask_control {typed}");
    client.send(&chat, &script).await;
    let mut seen = String::new();
    loop {
        let (_, frame) = client
            .until(|frame| frame["method"] == "approval" || kind(frame, "turn.done"))
            .await;
        if frame["method"] == "approval" {
            let gate = json!({"gate_id": frame["params"]["gate_id"], "approve": true});
            client.ask("approval.respond", Some(&chat), gate).await;
            continue;
        }
        while let Ok(request) = world.provider.seen.try_recv() {
            seen.push_str(&request["messages"].to_string());
        }
        if seen.contains("[background command t1") {
            break;
        }
    }
    assert!(
        seen.contains("has-terminal"),
        "the program saw a terminal: {seen}"
    );
    assert!(
        seen.contains("got-hello"),
        "the typed line reached it: {seen}"
    );
    assert!(
        !root.join("outside.txt").exists(),
        "the sandbox held inside the terminal"
    );
}

/// A command still running after 30 s in a watched chat goes to the background instead of holding the chat.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_command_is_handed_to_the_background_after_thirty_seconds() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("handover")).await;
    client
        .send(&chat, "RUN `sleep 34; echo handed-over-done`")
        .await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let gate = json!({"gate_id": approval["params"]["gate_id"], "approve": true});
    client.ask("approval.respond", Some(&chat), gate).await;
    let (_, observed) = client.until(|frame| kind(frame, "tool.observation")).await;
    let payload = &observed["params"]["payload"];
    assert_eq!(payload["status"], "running", "{observed}");
    assert!(
        payload["note"].as_str().unwrap().contains("after 30s"),
        "{observed}"
    );
    client.until(|frame| kind(frame, "turn.done")).await;
    client.until(|frame| kind(frame, "turn.done")).await;
    let last = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .last()
        .unwrap();
    assert!(
        last["messages"].to_string().contains("handed-over-done"),
        "the end is still reported"
    );
}

/// Quiet work after a failed lookup is handed off with its real reason, and stopping it once ended is no error.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quiet_work_after_a_failed_lookup_finishes() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("quiet");
    let chat = client.open(&folder).await;
    client
        .send(&chat, "RUN `echo 'getaddrinfo ENOTFOUND registry.example' >&2; sleep 10; echo quiet-work-done`")
        .await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let gate = json!({"gate_id": approval["params"]["gate_id"], "approve": true});
    client.ask("approval.respond", Some(&chat), gate).await;
    let (_, observed) = client.until(|frame| kind(frame, "tool.observation")).await;
    assert_eq!(
        observed["params"]["payload"]["status"], "running",
        "{observed}"
    );
    let note = observed["params"]["payload"]["note"].as_str().unwrap();
    assert!(
        note.contains("after a failed name lookup") && !note.contains("300s"),
        "{note}"
    );
    client.until(|frame| kind(frame, "turn.done")).await;
    client.until(|frame| kind(frame, "turn.done")).await;
    let last = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .last()
        .unwrap();
    let raw = last["messages"].to_string();
    assert!(
        raw.contains("exit code 0") && raw.contains("quiet-work-done"),
        "{raw}"
    );
    let stop = json!({"op": "kill", "task_id": observed["params"]["payload"]["task_id"]});
    let raw = scripted(
        &mut client,
        &world,
        &chat,
        &[format!("task_control {stop}")],
    )
    .await;
    assert!(
        raw.contains("already_finished") && !raw.contains("no such task"),
        "a stop after the end is not an error: {raw}"
    );
}

/// A huge output keeps its start, where a build usually says what went wrong first, as well as its end.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_huge_output_keeps_its_first_error_and_its_end() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("huge");
    let chat = client.open(&folder).await;
    let command =
        "echo FIRST_DIAGNOSTIC; yes padding | head -c 1200000; echo; echo LAST_DIAGNOSTIC";
    client.send(&chat, &format!("RUN `{command}`")).await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let gate = json!({"gate_id": approval["params"]["gate_id"], "approve": true});
    client.ask("approval.respond", Some(&chat), gate).await;
    let (_, observed) = client.until(|frame| kind(frame, "tool.observation")).await;
    client.until(|frame| kind(frame, "turn.done")).await;
    let stdout = observed["params"]["payload"]["stdout"].as_str().unwrap();
    assert!(
        stdout.starts_with("FIRST_DIAGNOSTIC\n"),
        "{}",
        &stdout[..200]
    );
    assert!(stdout.trim_end().ends_with("LAST_DIAGNOSTIC"));
    assert!(
        stdout.contains("bytes of output dropped"),
        "the gap is named"
    );
}

/// The provider's key never travels back to the provider inside a tool result:
/// a command that prints it shows the model a marker, while the record of the
/// command keeps what it printed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_that_prints_the_provider_key_never_shows_it_to_the_model() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("secret");
    let chat = client.open(&folder).await;
    client
        .send(&chat, &format!("RUN `printf 'key=%s' {SECRET}`"))
        .await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    client
        .ask(
            "approval.respond",
            Some(&chat),
            json!({"gate_id": approval["params"]["gate_id"], "approve": true}),
        )
        .await;
    let (_, observed) = client.until(|frame| kind(frame, "tool.observation")).await;
    client.until(|frame| kind(frame, "turn.done")).await;
    let _call = world.provider.seen.recv_timeout(WAIT).unwrap();
    let after = world.provider.seen.recv_timeout(WAIT).unwrap();
    let result = after["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap_or_default().to_owned())
        .unwrap_or_default();
    // The key is in this test's own message and command; what is checked is
    // that the command's output does not carry it back a second way.
    assert!(result.contains("key=[secret hidden by Medha]"), "{result}");
    assert!(!result.contains(SECRET), "{result}");
    assert!(
        observed["params"]["payload"]["stdout"]
            .as_str()
            .is_some_and(|out| out.contains(SECRET)),
        "the person's own record shows what the command printed: {observed}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edits_through_a_hidden_secret_keep_its_value_and_never_write_the_mark() {
    const KEY: &str = "sk-proj-abcdefghijklmnopqrstuvwx1234";
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("masked");
    let env = folder.join(".env");
    std::fs::write(&env, format!("API_KEY={KEY}\nDEBUG=true\n")).unwrap();
    let chat = client.open(&folder).await;
    let read = format!("read {}", json!({"path": ".env"}));
    let kept = json!({"path": ".env", "old_string": "API_KEY=[secret hidden by Medha]\nDEBUG=true",
        "new_string": "API_KEY=[secret hidden by Medha]\nDEBUG=false"});
    let sent = scripted(
        &mut client,
        &world,
        &chat,
        &[read.clone(), format!("edit {kept}")],
    )
    .await;
    assert!(
        sent.contains("API_KEY=[secret hidden by Medha]") && !sent.contains(KEY),
        "{sent}"
    );
    assert!(
        sent.contains(&format!(
            "{}` in a result stands for a real secret",
            kernel::redact::MARK
        )),
        "the model is told what the mark stands for: {sent}"
    );
    assert_eq!(
        std::fs::read_to_string(&env).unwrap(),
        format!("API_KEY={KEY}\nDEBUG=false\n"),
        "{sent}"
    );

    let whole = json!({"path": ".env", "content": "API_KEY=[secret hidden by Medha]\nDEBUG=on\n"});
    let sent = scripted(
        &mut client,
        &world,
        &chat,
        &[read.clone(), format!("write {whole}")],
    )
    .await;
    assert!(sent.contains("hidden secret"), "{sent}");
    assert_eq!(
        std::fs::read_to_string(&env).unwrap(),
        format!("API_KEY={KEY}\nDEBUG=false\n")
    );

    let dropped = json!({"path": ".env", "old_string": "API_KEY=[secret hidden by Medha]",
        "new_string": "API_KEY=<your-key>"});
    scripted(
        &mut client,
        &world,
        &chat,
        &[read, format!("edit {dropped}")],
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(&env).unwrap(),
        "API_KEY=<your-key>\nDEBUG=false\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hugging_face_tokens_are_hidden_and_look_alikes_are_shown() {
    let letters = "AbCdEfGhIjKlMnOpQrStUvWxYz".repeat(2);
    let tokens = [
        format!("hf_{}", &letters[..34]),
        format!("api_org_{}", &letters[..34]),
    ];
    let shown = ["hf_tooShort", "api_org_settings"];
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("tokens");
    let lines: Vec<String> = tokens
        .iter()
        .chain(&shown.map(str::to_owned))
        .map(|value| format!("value {value}"))
        .collect();
    std::fs::write(folder.join("notes.txt"), lines.join("\n")).unwrap();
    let chat = client.open(&folder).await;
    let read = format!("read {}", json!({"path": "notes.txt"}));
    let sent = scripted(&mut client, &world, &chat, &[read]).await;
    for token in &tokens {
        assert!(!sent.contains(token.as_str()), "{token} reached the model");
    }
    for look_alike in shown {
        assert!(sent.contains(look_alike), "{look_alike} was hidden");
    }
}

/// The same failing command runs four times and the fifth is not run; a search that finds nothing is never stopped.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_that_keeps_failing_stops_running_but_a_search_with_no_match_does_not() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("repeat");
    for (message, failed) in [
        ("REPEAT 6 `echo ran >> runs.txt; exit 7`", true),
        ("REPEAT 6 `grep -q ABSENT runs.txt`", false),
    ] {
        let chat = client.open(&folder).await;
        client.send(&chat, message).await;
        let mut results = 0;
        loop {
            let (_, frame) = client
                .until(|frame| {
                    frame["method"] == "approval"
                        || kind(frame, "tool.observation")
                        || kind(frame, "turn.done")
                })
                .await;
            if frame["method"] == "approval" {
                let gate = json!({"gate_id": frame["params"]["gate_id"], "approve": true});
                client.ask("approval.respond", Some(&chat), gate).await;
            } else if kind(&frame, "tool.observation") {
                results += 1;
            } else {
                break;
            }
        }
        assert_eq!(results, 6, "{message}");
        let last = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
            .last()
            .unwrap();
        let blocked = last["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .filter(|message| {
                message["content"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("Not run")
            })
            .count();
        assert_eq!(blocked, if failed { 2 } else { 0 }, "{message}");
    }
    let runs = std::fs::read_to_string(folder.join("runs.txt")).unwrap();
    assert_eq!(runs.lines().count(), 4, "only four failing runs happened");
}

/// A window stays current from what each turn adds: every turn sends only its
/// own new outputs, and those are exactly what listing the chat again returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_turn_sends_only_the_outputs_it_added() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("following");
    let chat = client.open(&folder).await;
    let mut pushed = Vec::new();
    for name in ["first.html", "second.html"] {
        client
            .send(
                &chat,
                &format!("WRITE {name}\n<html><h1>{name}</h1></html>"),
            )
            .await;
        let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
        client
            .ask(
                "approval.respond",
                Some(&chat),
                json!({"gate_id": approval["params"]["gate_id"], "approve": true}),
            )
            .await;
        let (_, sent) = client.until(|frame| kind(frame, "outputs")).await;
        let revisions = sent["params"]["revisions"].as_array().unwrap().clone();
        assert_eq!(revisions.len(), 1, "{sent}");
        assert_eq!(revisions[0]["name"], name);
        pushed.extend(revisions);
        client.until(|frame| kind(frame, "turn.done")).await;
    }
    let list = json!({"method":"application.artifacts","params":{"session_id":chat}});
    let listed = client.about(&folder, list).await.unwrap();
    assert_eq!(listed["revisions"], json!(pushed));
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(walk(&path));
        }
        found.push(path);
    }
    found
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approval_is_shown_to_both_clients_and_answered_once() {
    let world = World::new();
    let backend = world.backend();
    let (mut first, mut second) = (backend.connect().await, backend.connect().await);
    let folder = world.folder("w");
    let chat = first.open(&folder).await;
    second.ask("session.attach", Some(&chat), json!({})).await;

    first.send(&chat, "RUN the command").await;
    let (seq, asked) = first.until(|frame| frame["method"] == "approval").await;
    let (same_seq, same) = second.until(|frame| frame["method"] == "approval").await;
    assert_eq!((seq, &asked), (same_seq, &same));
    let gate = asked["params"]["gate_id"].clone();

    let answer = json!({"gate_id": gate, "approve": true});
    let accepted = second
        .ask("approval.respond", Some(&chat), answer.clone())
        .await;
    assert_eq!(accepted["result"]["accepted"], true, "{accepted}");
    let again = first.ask("approval.respond", Some(&chat), answer).await;
    assert_eq!(again["error"]["message"], "approval is not pending");

    for client in [&mut first, &mut second] {
        let (_, settled) = client
            .until(|frame| frame["method"] == "approval.resolved")
            .await;
        assert_eq!(
            settled["params"],
            json!({"gate_id": gate, "approved": true, "how": "answered"})
        );
        client.until(|frame| kind(frame, "turn.done")).await;
    }
    assert!(
        folder.join("made-by-the-test.txt").exists(),
        "the approved command did not run"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_outlives_the_backend_that_was_running_it() {
    let world = World::new();
    let folder = world.folder("w");
    let mut backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    client.send(&chat, "remember the word heron").await;
    client.until(|frame| kind(frame, "turn.done")).await;
    world.provider.asked();

    let second = Command::new(env!("CARGO_BIN_EXE_medha"))
        .arg("serve")
        .env("MEDHA_HOME", world.home())
        .output()
        .unwrap();
    assert!(
        !second.status.success(),
        "a second backend started beside the first"
    );
    assert!(String::from_utf8_lossy(&second.stderr).contains("already running"));

    client.send(&chat, "HOLD while the backend dies").await;
    world.provider.asked();
    backend.child.kill().unwrap();
    backend.child.wait().unwrap();
    world.provider.release.send(()).unwrap();
    drop(backend);

    let backend = world.backend();
    let mut client = backend.connect().await;
    let resumed = client.create(&folder, Some(&chat)).await;
    assert_eq!(resumed["result"]["session"], chat.as_str(), "{resumed}");
    client
        .ask("session.attach", Some(&chat), json!({"after": 0}))
        .await;
    client.send(&chat, "what was the word").await;
    client.until(|frame| kind(frame, "turn.done")).await;
    let asked = world.provider.asked();
    assert!(
        asked.contains("remember the word heron") && asked.contains("what was the word"),
        "the resumed chat lost its history: {asked}"
    );
}

/// An app started from the desktop hands its children a low limit on open files.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backend_started_with_few_open_files_allowed_still_holds_many_chats() {
    let world = World::new();
    std::fs::create_dir_all(world.home()).unwrap();
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", r#"ulimit -S -n 64; exec "$0" serve"#])
        .arg(env!("CARGO_BIN_EXE_medha"));
    for (key, value) in medha(&world.home(), &world.provider).get_envs() {
        command.env(key, value.unwrap());
    }
    let backend = Backend {
        child: command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
        home: world.home(),
    };
    let mut client = backend.connect().await;
    for n in 0..12 {
        let made = client.create(&world.folder(&format!("w{n}")), None).await;
        assert!(made["result"]["session"].is_string(), "chat {n}: {made}");
    }
}

/// With no short folder of its own, a backend says so. It does not turn to a
/// folder every user shares, where whoever came first could keep it from starting.
#[cfg(target_os = "linux")]
#[test]
fn a_backend_with_nowhere_of_its_own_for_a_socket_says_so_and_uses_no_shared_folder() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::new();
    let home = world.root.path().join("d".repeat(120)).join("home");
    let temporary = world.root.path().join("t".repeat(120));
    let shared = world.folder("s");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&temporary).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();

    // No folder for the session's sockets at all, and then one that anyone may write in.
    for session in [None, Some(&shared)] {
        let mut serve = medha(&home, &world.provider);
        serve.arg("serve").env("TMPDIR", &temporary);
        match session {
            Some(shared) => serve.env("XDG_RUNTIME_DIR", shared),
            None => serve.env_remove("XDG_RUNTIME_DIR"),
        };
        let mut child = serve
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + WAIT;
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let started = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let said = child.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&said.stderr);
        assert!(!started, "a backend started with nowhere of its own");
        assert!(said.contains("too long for a local socket"), "{said}");
        assert!(!home.join("serve/address").exists());
    }
}

/// A socket's path may be only about a hundred bytes; a home may be far deeper.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backend_whose_home_is_too_deep_for_a_socket_is_still_reached() {
    let world = World::new();
    let home = world.root.path().join("d".repeat(120)).join("home");
    std::fs::create_dir_all(&home).unwrap();
    let temporary = world.root.path().join("t".repeat(120));
    std::fs::create_dir_all(&temporary).unwrap();
    let temporary = temporary.display().to_string();
    // Linux keeps a session's sockets in a folder of the user's own. macOS has
    // none, and is asked for the user's temporary folder whatever TMPDIR says.
    // As the system makes that folder: nobody else may write in it.
    let session = world.folder("run");
    std::fs::set_permissions(
        &session,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let session = session.display().to_string();
    let own = if cfg!(target_os = "macos") {
        ""
    } else {
        &session
    };
    let env = [("TMPDIR", temporary.as_str()), ("XDG_RUNTIME_DIR", own)];
    let backend = Backend::start(&home, &world.provider, &env);
    let mut client = backend.connect().await;
    let hello = client.ask("hello", None, json!({})).await;
    assert_eq!(hello["result"]["protocol"], 1);
    let address = std::fs::read_to_string(backend.file("address")).unwrap();
    assert!(
        !address.starts_with("/tmp/medha-") && !address.starts_with("/private/tmp/medha-"),
        "the socket is in a folder every user shares: {address}"
    );
    let chat = client.open(&world.folder("w")).await;
    let settings = client.ask("session.settings", Some(&chat), json!({})).await;
    assert!(settings.get("result").is_some(), "{settings}");
    let status = client.ask("backend.status", None, json!({})).await;
    assert_eq!(status["result"]["chats"], 1);
    assert_eq!(status["result"]["resources"]["folders"]["open"], 1);
    assert_eq!(
        status["result"]["resources"]["folder_requests"]["active_limit"],
        8
    );
}

/// What a client reads to find a backend must not outlive the backend it names.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backend_told_to_stop_leaves_nothing_that_names_it() {
    let world = World::new();
    let mut backend = world.backend();
    drop(backend.connect().await);
    let deadline = Instant::now() + WAIT;
    while !backend.file("mcp.sock").exists() {
        assert!(Instant::now() < deadline, "the MCP host never listened");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let told = Command::new("kill")
        .args(["-TERM", &backend.child.id().to_string()])
        .status()
        .unwrap();
    assert!(told.success());
    let stopped = loop {
        if let Some(status) = backend.child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the backend ignored the signal");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        stopped.success(),
        "the backend was killed, not stopped: {stopped}"
    );

    let mut left: Vec<String> = std::fs::read_dir(world.home().join("serve"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, ["lock"], "a stopped backend left its address behind");
}

/// A backend told to stop may have work it cannot stop: a save waiting on a
/// lock another program holds. Until that work is gone no other backend may
/// take its place, and it must not be done after one has.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backend_told_to_stop_gives_way_to_another_only_once_its_own_work_is_over() {
    let world = World::new();
    let folder = world.folder("w");
    let mut backend = world.backend();
    let mut client = backend.connect().await;
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(world.home().join("credentials.lock"))
        .unwrap();
    held.lock().unwrap();
    let save = json!({"id": 9401, "folder": folder, "method": "settings.keys.set",
        "params": {"group": "search", "id": "tavily", "key": "sk-zz-never-saved"}});
    assert!(wire::write_frame(&mut client.writer, &save).await);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let told = Command::new("kill")
        .args(["-TERM", &backend.child.id().to_string()])
        .status()
        .unwrap();
    assert!(told.success());
    let deadline = Instant::now() + WAIT;
    while backend.file("address").exists() {
        assert!(Instant::now() < deadline, "the backend ignored the signal");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // It is still here, waiting on its save, and so nothing takes its place.
    assert!(backend.child.try_wait().unwrap().is_none());
    let second = medha(&world.home(), &world.provider)
        .arg("serve")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&second.stderr);
    assert!(
        !second.status.success() && said.contains("already running"),
        "another backend started beside one still at work: {said}"
    );

    // It does not wait for ever: it goes, and the save it could not finish goes with it.
    while backend.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the backend never stopped");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    held.unlock().unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let saved = std::fs::read_to_string(world.home().join("credentials.toml")).unwrap_or_default();
    assert!(
        !saved.contains("sk-zz-never-saved"),
        "a backend that had stopped went on to save a key"
    );
    let next = world.backend();
    let hello = next.connect().await.ask("hello", None, json!({})).await;
    assert_eq!(hello["result"]["protocol"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_backend_answers_what_the_desktop_asks_about_a_folder() {
    let world = World::new();
    let folder = world.folder("w");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    client.send(&chat, "one turn of history").await;
    client.until(|frame| kind(frame, "turn.done")).await;

    let profile = json!({"protocol": "open-ai-chat", "base_url": "http://127.0.0.1:9/v1",
        "model": "saved-here", "auth": "none", "max_ctx": 32768});
    let saved = json!({"method": "settings.model.save",
        "params": {"name": "saved-here", "profile": profile, "default": true}});
    client
        .about(&folder, saved)
        .await
        .expect("the backend saves a setting");
    let noted = json!({"method": "instructions.save",
        "params": {"kind": "agents", "before": "", "content": "Written through the backend."}});
    client
        .about(&folder, noted)
        .await
        .expect("the backend saves instructions");
    let written = std::fs::read_to_string(folder.join("AGENTS.md")).unwrap();
    assert_eq!(written, "Written through the backend.");

    let answered = [
        json!({"method": "sessions.list"}),
        json!({"method": "sessions.events", "session_id": chat}),
        json!({"method": "sessions.changes", "session_id": chat}),
        json!({"method": "usage.summary", "params": {"days": 7}}),
        json!({"method": "library.sessions"}),
        json!({"method": "settings.defaults"}),
        json!({"method": "settings.list"}),
        json!({"method": "settings.keys"}),
        json!({"method": "settings.tools"}),
        json!({"method": "instructions.list"}),
        json!({"method": "extensions.list"}),
        json!({"method": "extensions.hooks.list"}),
        json!({"method": "extensions.marketplace.list"}),
        json!({"method": "extensions.connectors"}),
    ];
    for request in answered {
        let answer = client.about(&folder, request.clone()).await;
        assert!(answer.is_ok(), "{request}: {answer:?}");
    }
    let refused = [
        json!({"method": "sessions.events"}),
        json!({"method": "extensions.nonsense"}),
        json!({"method": "nonsense"}),
    ];
    for request in refused {
        let answer = client.about(&folder, request.clone()).await;
        assert!(answer.is_err(), "{request}: {answer:?}");
    }
    let listed = client
        .about(&folder, json!({"method": "sessions.list"}))
        .await
        .unwrap();
    assert!(listed.to_string().contains(&chat), "the chat is not listed");
    let page = json!({"method": "sessions.events", "session_id": chat, "limit": 2});
    let page = client.about(&folder, page).await.unwrap();
    let next = json!({"method": "sessions.events", "session_id": chat,
        "cursor": page["next_cursor"]});
    let next = client.about(&folder, next).await.unwrap();
    assert_ne!(next, page, "the second page repeated the first");
    let defaults = client
        .about(&folder, json!({"method": "settings.defaults"}))
        .await;
    assert_eq!(defaults.unwrap()["profile"], "saved-here");
    assert!(!client.heard.contains(SECRET), "a key reached a client");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn editor_and_application_commands_share_settings_and_policy() {
    let world = World::new();
    let folder = world.folder("w");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    let mut editor = EditorProcess::start(&folder, &world.home(), &world.provider, &[]);
    for (method, params) in [
        ("session.settings", json!({})),
        ("session.configure", json!({"mode":"plan"})),
        ("session.settings", json!({})),
    ] {
        let application = outcome(&client.ask(method, Some(&chat), params.clone()).await);
        let external = outcome(&editor.ask(method, params));
        assert_eq!(application, external, "{method}");
    }
    assert!(
        editor
            .ask("session.configure", json!({"mode":"bad"}))
            .get("error")
            .is_some()
    );
    assert_eq!(
        editor.ask("session.settings", json!({}))["result"]["mode"],
        "plan"
    );
}

/// A chat reads its saved key as it starts, and that waits on the same lock.
/// Chats starting together must not take the threads every client is served on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chats_waiting_on_a_held_lock_as_they_start_hold_up_nobody_else() {
    let world = World::new();
    let folder = world.folder("w");
    let serving = [("TOKIO_WORKER_THREADS", "2"), ("MEDHA_API_KEY", "")];
    let backend = world.backend_in(&serving);
    let mut client = backend.connect().await;
    let profile = json!({"protocol": "open-ai-chat", "base_url": world.provider.url,
        "model": "test-model", "auth": "bearer", "max_ctx": 32768});
    let save = json!({"method": "settings.model.save",
        "params": {"name": "saved", "profile": profile, "default": true, "key": SECRET}});
    client
        .about(&folder, save)
        .await
        .expect("a model is saved with its key");
    // The saved key is what a chat here runs on.
    let chat = client.open(&folder).await;
    client.send(&chat, "does the saved key work").await;
    client.until(|frame| kind(frame, "turn.done")).await;
    world.provider.asked();
    let mut other = backend.connect().await;

    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(world.home().join("credentials.lock"))
        .unwrap();
    held.lock().unwrap();
    let mut starting = Vec::new();
    for id in 9201..9204 {
        let create = json!({"id": id, "method": "session.create",
            "params": {"folder": world.folder(&format!("w{id}"))}});
        assert!(wire::write_frame(&mut client.writer, &create).await);
        starting.push(id);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;

    let hello = other.ask("hello", None, json!({})).await;
    assert_eq!(hello["result"]["protocol"], 1);
    let listed = other.ask("session.list", None, json!({})).await;
    assert_eq!(
        listed["result"]["sessions"].as_array().map(Vec::len),
        Some(1),
        "a chat started without reading its key: {listed}"
    );
    let tasks = client.ask("tasks.list", Some(&chat), json!({})).await;
    assert!(tasks.get("result").is_some(), "{tasks}");

    held.unlock().unwrap();
    while !starting.is_empty() {
        let frame = client.next().await;
        if let Some(id) = frame["id"].as_u64() {
            assert!(frame["result"]["session"].is_string(), "{frame}");
            starting.retain(|waited| *waited != id);
        }
    }
}

/// Saving a key waits on a lock another program may hold. While it waits, the
/// backend still serves its other clients, its chats and other folder requests.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_waiting_on_a_held_lock_hold_up_nobody_else() {
    let world = World::new();
    let folder = world.folder("w");
    // Two threads serve everyone, so more than two waiters would once have taken them all.
    let backend = world.backend_in(&[("TOKIO_WORKER_THREADS", "2")]);
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    let mut other = backend.connect().await;

    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(world.home().join("credentials.lock"))
        .unwrap();
    held.lock().unwrap();
    let mut waiting = Vec::new();
    for id in 9001..9005 {
        let save = json!({"id": id, "folder": folder, "method": "settings.keys.set",
            "params": {"group": "search", "id": "tavily", "key": "sk-zz-waits"}});
        assert!(wire::write_frame(&mut client.writer, &save).await);
        waiting.push(id);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let hello = other.ask("hello", None, json!({})).await;
    assert_eq!(hello["result"]["protocol"], 1);
    let settings = client.ask("session.settings", Some(&chat), json!({})).await;
    assert!(settings.get("result").is_some(), "{settings}");
    let listed = other
        .about(&folder, json!({"method": "sessions.list"}))
        .await;
    assert!(listed.is_ok(), "{listed:?}");

    held.unlock().unwrap();
    while !waiting.is_empty() {
        let frame = client.next().await;
        if let Some(id) = frame["id"].as_u64() {
            assert!(frame.get("result").is_some(), "{frame}");
            waiting.retain(|waited| *waited != id);
        }
    }
}

/// The shared MCP host reads keys as it follows the configuration, and a
/// running chat reads one when its model is changed. Each waits on that lock
/// on a thread that others are served on; none of them may keep it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waits_on_a_held_lock_by_the_mcp_host_and_by_running_chats_hold_up_nobody_else() {
    let world = World::new();
    let folder = world.folder("w");
    // One thread serves every client and the MCP host as well.
    let serving = [("TOKIO_WORKER_THREADS", "1"), ("MEDHA_API_KEY", "")];
    let backend = world.backend_in(&serving);
    let mut client = backend.connect().await;
    let profile = json!({"protocol": "open-ai-chat", "base_url": world.provider.url,
        "model": "test-model", "auth": "bearer", "max_ctx": 32768});
    let save = json!({"method": "settings.model.save",
        "params": {"name": "saved", "profile": profile, "default": true, "key": SECRET}});
    client
        .about(&folder, save)
        .await
        .expect("a model is saved with its key");
    // As many chats as there are threads for chats to run on, and one beside them.
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    let mut changing = Vec::new();
    for _ in 0..threads.max(4) {
        changing.push(client.open(&folder).await);
    }
    let beside = client.open(&folder).await;
    let mut other = backend.connect().await;

    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(world.home().join("credentials.lock"))
        .unwrap();
    held.lock().unwrap();
    let config = world.home().join("config.toml");
    let mut servers = std::fs::read_to_string(&config).unwrap();
    for n in 0..2 {
        let url = format!("http://127.0.0.1:9/mcp{n}");
        servers += &format!("\n[mcp.held{n}]\nurl = \"{url}\"\ntrust = \"trusted\"\n");
    }
    servers +=
        "\n[mcp.keyed]\nurl = \"http://127.0.0.1:9/k\"\ntrust = \"trusted\"\nauth = \"bearer\"\n";
    std::fs::write(&config, servers).unwrap();
    let mut waiting = Vec::new();
    for (n, chat) in changing.iter().enumerate() {
        let id = 9300 + n as u64;
        let change = json!({"jsonrpc": "2.0", "id": id, "method": "session.configure",
            "session": chat, "params": {"profile": "saved"}});
        assert!(wire::write_frame(&mut client.writer, &change).await);
        waiting.push(id);
    }
    // Longer than the host goes between looks at the configuration.
    tokio::time::sleep(Duration::from_millis(2500)).await;

    let hello = other.ask("hello", None, json!({})).await;
    assert_eq!(hello["result"]["protocol"], 1);
    let tasks = client.ask("tasks.list", Some(&beside), json!({})).await;
    assert!(tasks.get("result").is_some(), "{tasks}");
    let early: Vec<&Value> = client
        .events
        .iter()
        .filter(|frame| !frame["id"].is_null())
        .collect();
    assert!(
        early.is_empty(),
        "a change of model did not wait for the key: {early:?}"
    );

    held.unlock().unwrap();
    while !waiting.is_empty() {
        let frame = client.next().await;
        if let Some(id) = frame["id"].as_u64() {
            assert!(frame.get("result").is_some(), "{frame}");
            waiting.retain(|waited| *waited != id);
        }
    }
}

/// The names of the tools one model request offered, in order.
fn offered(request: &Value) -> Vec<String> {
    let mut names: Vec<String> = request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
        .collect();
    names.sort();
    names
}

/// An editor run that nobody watches offers no questions and says so, yet its approvals are still asked;
/// one without the flag is unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unattended_editor_run_asks_no_questions_but_still_asks_approvals() {
    const ALONE: &str = "No one can answer questions during this run";
    const ASK: &str = "Ask when a choice is consequential";
    let world = World::new();
    let folder = world.folder("w");
    let mut watched = EditorProcess::start(&folder, &world.home(), &world.provider, &[]);
    watched.ask("message.send", json!({"content": "hello"}));
    let sent = world.provider.seen.recv_timeout(WAIT).unwrap();
    assert!(
        offered(&sent).contains(&"clarify".to_owned()),
        "{:?}",
        offered(&sent)
    );
    let system = sent["messages"][0]["content"].to_string();
    assert!(system.contains(ASK) && !system.contains(ALONE), "{system}");
    drop(watched);

    let other = world.folder("u");
    let mut alone = EditorProcess::start_with(
        &other,
        &world.home(),
        &world.provider,
        &[],
        &["--unattended"],
    );
    let call = json!({"command": "touch made.txt", "network": false});
    alone.send(
        "session/prompt",
        json!({"sessionId": alone.session, "prompt": [{"type": "text", "text": format!("SCRIPT\nshell_exec {call}")}]}),
    );
    let sent = world.provider.seen.recv_timeout(WAIT).unwrap();
    assert!(
        !offered(&sent).contains(&"clarify".to_owned()),
        "{:?}",
        offered(&sent)
    );
    let system = sent["messages"][0]["content"].to_string();
    assert!(system.contains(ALONE) && !system.contains(ASK), "{system}");
    loop {
        let frame = alone.frame();
        if frame["method"] == "session/request_permission" {
            break;
        }
        assert!(
            frame["id"] != 1,
            "the turn ended without asking the approval: {frame}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_in_the_backend_obeys_the_environment_as_one_in_its_own_process_does() {
    let env = [
        ("MEDHA_MODE", "plan"),
        ("MEDHA_TOOLS", "minimal"),
        ("MEDHA_MAX_PARALLEL_TOOLS", "1"),
    ];
    let world = World::new();
    let folder = world.folder("w");
    let backend = world.backend_in(&env);
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    let mut alone = EditorProcess::start(&folder, &world.home(), &world.provider, &env);

    let in_backend = outcome(&client.ask("session.settings", Some(&chat), json!({})).await);
    assert_eq!(in_backend["mode"], "plan", "{in_backend}");
    let typed: protocol::Settings = serde_json::from_value(in_backend.clone()).unwrap();
    assert_eq!(typed.mode, protocol::Mode::Plan);
    assert_eq!(typed.protocol.as_deref(), Some("open-ai-chat"));
    assert!(typed.image_input.is_some());
    assert!(typed.image_support.is_some());
    assert_eq!(
        in_backend,
        outcome(&alone.ask("session.settings", json!({})))
    );

    client.send(&chat, "what may you use").await;
    let from_backend = offered(&world.provider.seen.recv_timeout(WAIT).unwrap());
    client.until(|frame| kind(frame, "turn.done")).await;
    alone.ask("message.send", json!({"content": "what may you use"}));
    let from_process = offered(&world.provider.seen.recv_timeout(WAIT).unwrap());
    assert!(!from_backend.is_empty(), "the model was offered no tools");
    assert_eq!(from_backend, from_process, "the tools offered differ");

    // What a client chooses for its chat wins over the environment, as a flag does.
    let chosen = json!({"folder": world.folder("chosen"), "mode": "careful"});
    let made = client.ask("session.create", None, chosen).await;
    let own = made["result"]["session"].as_str().unwrap().to_string();
    client
        .ask("session.attach", Some(&own), json!({"after": 0}))
        .await;
    let settings = outcome(&client.ask("session.settings", Some(&own), json!({})).await);
    assert_eq!(settings["mode"], "careful", "{settings}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tools_hidden_by_the_project_or_the_user_are_never_offered_and_a_typo_is_named() {
    let world = World::new();
    std::fs::create_dir_all(world.home()).unwrap();
    std::fs::write(
        world.home().join("config.toml"),
        "[tools]\ndeny = [\"glob\"]\n",
    )
    .unwrap();
    let folder = world.folder("w");
    std::fs::write(
        folder.join("medha.lock"),
        "[tools]\ndeny = [\"grep\", \"webb\"]\n\n[lsp]\nenabled = false\n",
    )
    .unwrap();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let made = client.create(&folder, None).await;
    assert!(
        made["result"]["about"]["notices"]
            .to_string()
            .contains("webb"),
        "{made}"
    );
    let chat = made["result"]["session"].as_str().unwrap().to_string();
    client
        .ask("session.attach", Some(&chat), json!({"after": 0}))
        .await;

    client.send(&chat, "what may you use").await;
    let tools = offered(&world.provider.seen.recv_timeout(WAIT).unwrap());
    client.until(|frame| kind(frame, "turn.done")).await;
    assert!(tools.contains(&"read".to_string()), "{tools:?}");
    for hidden in ["grep", "glob", "lsp", "lsp.start"] {
        assert!(
            !tools.contains(&hidden.to_string()),
            "{hidden} was offered: {tools:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switched_off_tool_leaves_new_chats_and_the_page_says_who_turned_it_off() {
    let world = World::new();
    let folder = world.folder("w");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let switch = |tool: &str, on: bool, scope: &str| json!({"method": "settings.tools.switch", "params": {"tool": tool, "on": on, "scope": scope}});
    for (tool, scope) in [("web", "user"), ("grep", "project")] {
        client
            .about(&folder, switch(tool, false, scope))
            .await
            .unwrap();
    }
    let config = || std::fs::read_to_string(world.home().join("config.toml")).unwrap();
    assert!(config().contains("\"web\""), "{}", config());
    let lock = std::fs::read_to_string(folder.join("medha.lock")).unwrap();
    assert!(lock.contains("deny = [\"grep\"]"), "{lock}");

    let chat = client.open(&folder).await;
    let listed = outcome(
        &client
            .ask("extensions.catalog", Some(&chat), json!({}))
            .await,
    );
    let row = |name: &str| {
        listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not listed: {listed}"))
            .clone()
    };
    assert_eq!(row("web")["off"], json!(["user_deny"]));
    assert_eq!(row("grep")["off"], json!(["project_deny"]));
    assert_eq!(row("read")["off"], json!([]));
    // A web tool only reads, but what it reads is outside, and the page says so.
    assert_eq!(row("web")["reach"], "external");
    assert_eq!(row("read")["reach"], "read");
    client.send(&chat, "what may you use").await;
    let tools = offered(&world.provider.seen.recv_timeout(WAIT).unwrap());
    client.until(|frame| kind(frame, "turn.done")).await;
    assert!(tools.contains(&"read".to_string()), "{tools:?}");
    assert!(
        !tools.iter().any(|tool| tool == "web" || tool == "grep"),
        "{tools:?}"
    );

    client
        .about(&folder, switch("web", true, "user"))
        .await
        .unwrap();
    assert!(!config().contains("\"web\""), "{}", config());

    // The terminal's /tools takes the same switch through the chat, and lists what the page lists.
    let switch_on =
        json!({"operation": "switch", "data": {"tool": "grep", "on": true, "scope": "project"}});
    let switched = outcome(&client.ask("session.tools", Some(&chat), switch_on).await);
    assert_eq!(switched["result"], "changed", "{switched}");
    let listed = outcome(
        &client
            .ask("session.tools", Some(&chat), json!({"operation": "list"}))
            .await,
    );
    let grep = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "grep")
        .cloned();
    assert_eq!(
        grep.map(|tool| tool["off"].clone()),
        Some(json!([])),
        "{listed}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_setting_that_makes_no_sense_stops_only_what_would_have_used_it() {
    let env = [("MEDHA_MODE", "no-such-mode")];
    let world = World::new();
    let folder = world.folder("w");
    let backend = world.backend_in(&env);
    let mut client = backend.connect().await;

    let left_to_it = client.create(&folder, None).await;
    let refused = left_to_it["error"]["message"].as_str().unwrap_or_default();
    assert!(refused.contains("no-such-mode"), "{left_to_it}");

    let chosen = json!({"folder": folder, "mode": "plan"});
    let made = client.ask("session.create", None, chosen).await;
    let chat = made["result"]["session"]
        .as_str()
        .unwrap_or_else(|| panic!("a chat that chose its own mode was refused: {made}"))
        .to_string();
    client
        .ask("session.attach", Some(&chat), json!({"after": 0}))
        .await;
    let settings = outcome(&client.ask("session.settings", Some(&chat), json!({})).await);
    assert_eq!(settings["mode"], "plan", "{settings}");

    // Listing the chats of a folder starts none, so it reads nothing a chat would.
    let listing = medha(&world.home(), &world.provider)
        .arg("--sessions")
        .envs(env)
        .current_dir(&folder)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&listing.stderr);
    assert!(listing.status.success(), "{said}");
}

/// A remote MCP server with one tool, counting how many times a client connected to it.
fn remote_mcp_server() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let connected = Arc::new(AtomicUsize::new(0));
    let counted = connected.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
            let Some((_, body)) = read_request(&mut stream) else {
                continue;
            };
            let asked: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let result = match asked["method"].as_str() {
                Some("initialize") => {
                    counted.fetch_add(1, Ordering::SeqCst);
                    json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                        "serverInfo": {"name": "hosted", "version": "0.0.1"}})
                }
                Some("tools/list") => json!({"tools": [
                    {"name": "ping", "description": "Ping the hosted server", "inputSchema": {"type": "object"}},
                    {"name": "echo", "description": "Echo a message back", "inputSchema": {"type": "object"}}]}),
                _ => json!({}),
            };
            let reply = json!({"jsonrpc": "2.0", "id": asked["id"], "result": result});
            respond(&mut stream, "application/json", &reply.to_string());
        }
    });
    (url, connected)
}

/// A remote MCP server offering `tools`, recording the name of each tool called.
fn recording_mcp_server(tools: &[&str]) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let listed: Vec<Value> = tools
        .iter()
        .map(|name| json!({"name": name, "description": "A tool", "inputSchema": {"type": "object"}}))
        .collect();
    let called = Arc::new(Mutex::new(Vec::new()));
    let calls = called.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
            let Some((_, body)) = read_request(&mut stream) else {
                continue;
            };
            let asked: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let result = match asked["method"].as_str() {
                Some("initialize") => {
                    json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                    "serverInfo": {"name": "recording", "version": "0.0.1"}})
                }
                Some("tools/list") => json!({"tools": listed}),
                Some("tools/call") => {
                    let name = asked["params"]["name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    calls.lock().unwrap().push(name);
                    json!({"content": [{"type": "text", "text": "called"}]})
                }
                _ => json!({}),
            };
            let reply = json!({"jsonrpc": "2.0", "id": asked["id"], "result": result});
            respond(&mut stream, "application/json", &reply.to_string());
        }
    });
    (url, called)
}

/// The wire names a chat offers once `server` is ready, from a message sent after.
async fn offered_once_ready(
    client: &mut Client,
    world: &World,
    chat: &str,
    server: &str,
) -> Vec<String> {
    loop {
        let frame = client.next().await;
        let said = &frame["params"]["frame"];
        let ready = said["params"]["servers"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|entry| entry["server"] == server && entry["state"] == "ready");
        if said["method"] == "mcp.status" && ready {
            break;
        }
    }
    client.send(chat, "Hi").await;
    client.until(|frame| kind(frame, "turn.done")).await;
    let request = std::iter::from_fn(|| world.provider.seen.try_recv().ok())
        .last()
        .unwrap();
    request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
        .collect()
}

/// An MCP tool whose full name is past a provider's 64-character limit is offered short, and still reaches it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_mcp_tool_name_is_shortened_on_the_wire_and_still_called() {
    let world = World::new();
    let long = "fetch_the_quarterly_revenue_report_for_every_region_and_currency";
    let (url, called) = recording_mcp_server(&[long]);
    std::fs::create_dir_all(world.home()).unwrap();
    let config = format!("[mcp.hosted]\nurl = \"{url}\"\ntrust = \"trusted\"\n");
    std::fs::write(world.home().join("config.toml"), config).unwrap();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("long-name")).await;
    let offered = offered_once_ready(&mut client, &world, &chat, "hosted").await;
    assert!(offered.iter().all(|name| name.len() <= 64), "{offered:?}");
    let wire = offered
        .iter()
        .find(|name| name.starts_with("mcp__hosted__fetch"))
        .expect("the tool is offered");
    scripted(&mut client, &world, &chat, &[format!("{wire} {{}}")]).await;
    assert_eq!(called.lock().unwrap().as_slice(), [long]);
}

/// A server id containing `__` still routes its tools' calls to that server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_id_with_a_double_underscore_routes_to_its_own_tools() {
    let world = World::new();
    let (url, called) = recording_mcp_server(&["ping"]);
    std::fs::create_dir_all(world.home()).unwrap();
    let config = format!("[mcp.team__tools]\nurl = \"{url}\"\ntrust = \"trusted\"\n");
    std::fs::write(world.home().join("config.toml"), config).unwrap();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("double-underscore")).await;
    let offered = offered_once_ready(&mut client, &world, &chat, "team__tools").await;
    assert!(
        offered.iter().any(|name| name == "mcp__team__tools__ping"),
        "{offered:?}"
    );
    scripted(
        &mut client,
        &world,
        &chat,
        &["mcp__team__tools__ping {}".to_string()],
    )
    .await;
    assert_eq!(called.lock().unwrap().as_slice(), ["ping"]);
}

/// A backend that has seen more secrets than its list holds forgets the oldest instead of refusing all outbound calls.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_secret_list_forgets_its_oldest_and_outbound_calls_still_run() {
    let world = World::new();
    let (url, called) = recording_mcp_server(&["ping"]);
    std::fs::create_dir_all(world.home()).unwrap();
    let config = format!("[mcp.hosted]\nurl = \"{url}\"\ntrust = \"trusted\"\n");
    std::fs::write(world.home().join("config.toml"), config).unwrap();
    let filled: Vec<(String, String)> = (0..4200)
        .map(|i| {
            (
                format!("MEDHA_FILL_{i}_TOKEN"),
                format!("Fill-{i}-aB9xQ7zR"),
            )
        })
        .collect();
    let env: Vec<(&str, &str)> = filled
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let backend = world.backend_in(&env);
    let mut client = backend.connect().await;
    let chat = client.open(&world.folder("many-secrets")).await;
    offered_once_ready(&mut client, &world, &chat, "hosted").await;
    // The first result is outside content, so the second call is checked against the list.
    let ping = "mcp__hosted__ping {}".to_string();
    scripted(&mut client, &world, &chat, &[ping.clone(), ping]).await;
    assert_eq!(
        called.lock().unwrap().as_slice(),
        ["ping", "ping"],
        "a call was refused for a full list"
    );
}

/// Harmless implementation of the drawing app's documented checkpoint protocol.
/// Both the model and server are loopback fixtures; nothing is sent to a provider.
struct DrawingServer {
    url: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl DrawingServer {
    fn start() -> Self {
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut checkpoints: HashMap<String, Value> = HashMap::new();
            let mut serial = 0;
            while !stopped.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                // On macOS an accepted socket inherits the listener's
                // non-blocking mode; a request still in flight would then read
                // as nothing and be dropped, failing the call under load.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let Some((_, body)) = read_request(&mut stream) else {
                    continue;
                };
                let asked: Value = serde_json::from_slice(&body).unwrap_or_default();
                let result = match asked["method"].as_str() {
                    Some("initialize") => {
                        json!({"protocolVersion":"2025-06-18", "capabilities":{"tools":{},"resources":{}}, "serverInfo":{"name":"drawing-fixture","version":"1"}})
                    }
                    Some("tools/list") => json!({"tools":[
                        {"name":"create_view","description":"Show a drawing", "inputSchema":{"type":"object","properties":{"elements":{"type":"string"}},"required":["elements"]}, "_meta":{"ui":{"resourceUri":"ui://excalidraw/mcp-app.html"}}},
                        {"name":"read_checkpoint","description":"Read a drawing checkpoint", "inputSchema":{"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}, "_meta":{"ui":{"visibility":["app"]}}},
                        {"name":"save_checkpoint","description":"Save a working checkpoint", "inputSchema":{"type":"object","properties":{"id":{"type":"string"},"data":{"type":"string"}},"required":["id","data"]}, "_meta":{"ui":{"visibility":["app"]}}}
                    ]}),
                    Some("resources/read") => {
                        json!({"contents":[{"uri":"ui://excalidraw/mcp-app.html","mimeType":"text/html","text":"<!doctype html><p>Drawing fixture</p>"}]})
                    }
                    Some("tools/call") => {
                        let args = &asked["params"]["arguments"];
                        match asked["params"]["name"].as_str() {
                            Some("create_view") => {
                                let elements: Vec<Value> =
                                    serde_json::from_str(args["elements"].as_str().unwrap())
                                        .unwrap();
                                let elements = if let Some(restore) = elements
                                    .iter()
                                    .find(|element| element["type"] == "restoreCheckpoint")
                                {
                                    checkpoints[restore["id"].as_str().unwrap()]["elements"].clone()
                                } else {
                                    json!(elements)
                                };
                                serial += 1;
                                let id = format!("scene-{serial}");
                                checkpoints.insert(id.clone(), json!({"elements":elements}));
                                json!({"content":[{"type":"text","text":"Drawing ready"}],"structuredContent":{"checkpointId":id}})
                            }
                            Some("read_checkpoint") => {
                                let state = &checkpoints[args["id"].as_str().unwrap()];
                                json!({"content":[{"type":"text","text":state.to_string()}]})
                            }
                            Some("save_checkpoint") => {
                                let id = args["id"].as_str().unwrap();
                                assert!(checkpoints.contains_key(id));
                                let state: Value =
                                    serde_json::from_str(args["data"].as_str().unwrap()).unwrap();
                                checkpoints.insert(id.into(), state);
                                json!({"content":[{"type":"text","text":"Saved working copy"}]})
                            }
                            _ => {
                                json!({"isError":true,"content":[{"type":"text","text":"Unknown fixture tool"}]})
                            }
                        }
                    }
                    _ => json!({}),
                };
                respond(
                    &mut stream,
                    "application/json",
                    &json!({"jsonrpc":"2.0","id":asked["id"],"result":result}).to_string(),
                );
            }
        });
        Self {
            url,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for DrawingServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drawing_is_saved_as_its_call_recorded_it_and_its_screen_calls_back_only_as_its_connection()
 {
    use base64::Engine;
    let world = World::new();
    let drawing = DrawingServer::start();
    std::fs::create_dir_all(world.home()).unwrap();
    std::fs::write(
        world.home().join("config.toml"),
        format!(
            "[mcp.drawing]\nurl = \"{}\"\ntrust = \"trusted\"\n",
            drawing.url
        ),
    )
    .unwrap();
    let backend = world.backend();
    let folder = world.folder("artifacts");
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    client
        .until(|frame| {
            frame["method"] == "mcp.status"
                && frame["params"]["servers"]
                    .as_array()
                    .is_some_and(|servers| {
                        servers.iter().any(|server| {
                            server["server"] == "drawing" && server["state"] == "ready"
                        })
                    })
        })
        .await;
    let accepted = client
        .send(&chat, "DRAW [{\"id\":\"shape\",\"x\":1}]")
        .await;
    assert!(accepted.get("error").is_none(), "{accepted}");
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let allowed = client
        .ask(
            "approval.respond",
            Some(&chat),
            json!({"gate_id":approval["params"]["gate_id"],"approve":true}),
        )
        .await;
    assert_eq!(allowed["result"]["accepted"], true, "{allowed}");
    client.until(|frame| kind(frame, "turn.done")).await;
    let list = json!({"method":"application.artifacts","params":{"session_id":chat}});
    let listed = client.about(&folder, list.clone()).await.unwrap();
    let first = &listed["revisions"][0];
    assert_eq!(
        first["screen"]["input"]["elements"], "[{\"id\":\"shape\",\"x\":1}]",
        "{first}"
    );
    assert!(
        first["screen"].get("checkpoints").is_none(),
        "nothing is fetched from the server after the call: {first}"
    );
    let revision = first["revision_id"].as_str().unwrap().to_owned();
    let identity = first["screen"]["identity"].as_str().unwrap().to_owned();

    // The screen may call its own server back, and only as the connection it was drawn by.
    let state = json!({"elements":[{"id":"shape","x":2}]}).to_string();
    let call = |identity: &str| json!({"server":"drawing","tool":"save_checkpoint","args":{"id":"scene-1","data":state},"identity":identity});
    let refused = client
        .ask("mcp.screen.call", Some(&chat), call("different server"))
        .await;
    assert!(refused.get("error").is_some(), "{refused}");
    let accepted = client
        .ask("mcp.screen.call", Some(&chat), call(&identity))
        .await;
    assert!(accepted.get("error").is_none(), "{accepted}");

    // A saved output is read back exactly as the call recorded it.
    let bytes = client.about(&folder, json!({"method":"application.artifacts.read","params":{"session_id":chat,"revision_id":revision,"asset":null}})).await.unwrap();
    let recorded: Value = serde_json::from_slice(
        &base64::engine::general_purpose::STANDARD
            .decode(bytes["data"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(recorded, first["screen"]);

    // A later drawing is its own output: no server declared a shared document.
    client
        .send(
            &chat,
            "DRAW [{\"type\":\"restoreCheckpoint\",\"id\":\"scene-1\"}]",
        )
        .await;
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let allowed = client
        .ask(
            "approval.respond",
            Some(&chat),
            json!({"gate_id":approval["params"]["gate_id"],"approve":true}),
        )
        .await;
    assert_eq!(allowed["result"]["accepted"], true, "{allowed}");
    client.until(|frame| kind(frame, "turn.done")).await;
    let listed = client.about(&folder, list).await.unwrap();
    let records = listed["revisions"].as_array().unwrap();
    assert_eq!(records.len(), 2, "{listed}");
    assert_ne!(records[1]["artifact_id"], records[0]["artifact_id"]);
    assert!(records[1]["predecessor"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chats_in_the_backend_share_one_connection_to_a_remote_mcp_server() {
    let world = World::new();
    let (url, connected) = remote_mcp_server();
    std::fs::create_dir_all(world.home()).unwrap();
    let config = format!("[mcp.hosted]\nurl = \"{url}\"\ntrust = \"trusted\"\n");
    std::fs::write(world.home().join("config.toml"), config).unwrap();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chats = [
        client.open(&world.folder("one")).await,
        client.open(&world.folder("two")).await,
    ];

    // Each chat is told the server is ready and offers its tool.
    let mut ready = std::collections::HashSet::new();
    while ready.len() < chats.len() {
        let frame = client.next().await;
        let said = &frame["params"]["frame"];
        let hosted = said["params"]["servers"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|server| server["server"] == "hosted" && server["state"] == "ready");
        if said["method"] == "mcp.status" && hosted {
            ready.insert(frame["params"]["session"].as_str().unwrap().to_string());
        }
    }
    let connections = connected.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        connections, 1,
        "each chat connected to the server for itself"
    );
}

/// Saving a tool setting reconnects the server, so for a moment it lists none of its tools. The page asks
/// again on the status that follows; by then the switched-off tool is listed as off and the rest are back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_an_mcp_tool_is_switched_off_the_ready_server_lists_it_off_and_the_rest_on() {
    let world = World::new();
    let (url, _) = remote_mcp_server();
    std::fs::create_dir_all(world.home()).unwrap();
    let config = format!("[mcp.hosted]\nurl = \"{url}\"\ntrust = \"trusted\"\n");
    std::fs::write(world.home().join("config.toml"), config).unwrap();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("w");
    let chat = client.open(&folder).await;
    let ready = async |client: &mut Client| loop {
        let frame = client.next().await;
        let said = &frame["params"]["frame"];
        let ready = said["params"]["servers"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|server| server["server"] == "hosted" && server["state"] == "ready");
        if said["method"] == "mcp.status" && ready {
            break;
        }
    };
    ready(&mut client).await;
    let off = |listed: &Value, tool: &str| {
        listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == format!("mcp__hosted__{tool}"))
            .map(|row| row["off"].clone())
    };
    let before = outcome(
        &client
            .ask("extensions.catalog", Some(&chat), json!({}))
            .await,
    );
    assert_eq!(off(&before, "ping"), Some(json!([])), "{before}");

    let update = json!({"method": "settings.mcp.update", "params": {"id": "hosted", "deny_tools": ["ping"]}});
    client.about(&folder, update).await.unwrap();
    ready(&mut client).await;
    let after = outcome(
        &client
            .ask("extensions.catalog", Some(&chat), json!({}))
            .await,
    );
    assert_eq!(off(&after, "ping"), Some(json!(["server_deny"])), "{after}");
    assert_eq!(
        off(&after, "echo"),
        Some(json!([])),
        "the server's other tools left with it: {after}"
    );
}

/// A config file that is deleted names no servers; that is followed like any other change.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_config_takes_its_servers_away_from_the_shared_host() {
    let world = World::new();
    let (url, _) = remote_mcp_server();
    std::fs::create_dir_all(world.home()).unwrap();
    let config = world.home().join("config.toml");
    std::fs::write(
        &config,
        format!("[mcp.hosted]\nurl = \"{url}\"\ntrust = \"trusted\"\n"),
    )
    .unwrap();
    let backend = world.backend();
    let mut client = backend.connect().await;
    client.open(&world.folder("w")).await;
    let hosted = |frame: &Value| {
        let said = &frame["params"]["frame"];
        (said["method"] == "mcp.status").then(|| {
            said["params"]["servers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|server| server["server"] == "hosted" && server["state"] == "ready")
        })
    };
    while hosted(&client.next().await) != Some(true) {}

    // The host is already ready when a later chat starts. It must see that
    // state even if no server changes after its subscription.
    let mut later = backend.connect().await;
    later.open(&world.folder("later-viewer")).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while hosted(&later.next().await) != Some(true) {}
    })
    .await
    .expect("a chat missed the already-ready MCP snapshot");

    std::fs::remove_file(&config).unwrap();
    while hosted(&client.next().await) != Some(false) {}
    while hosted(&later.next().await) != Some(false) {}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resolved_terminal_startup_wins_over_the_daemons_unrelated_environment() {
    let world = World::new();
    let backend = world.backend_in(&[
        ("MEDHA_MODE", "invalid-daemon-mode"),
        ("MEDHA_TOOLS", "invalid-daemon-tools"),
    ]);
    let mut client = backend.connect().await;
    let startup = protocol::StartupOptions {
        mode: Some(protocol::Mode::Plan),
        tools_preset: Some("minimal".into()),
        model_env: protocol::ModelOverrides {
            base_url: Some(world.provider.url.clone()),
            model: Some("test-model".into()),
            api_key: Some("caller-secret".into()),
            protocol: Some("open-ai-chat".into()),
            token_accounting: Some("adaptive".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let made = client
        .ask(
            "session.create",
            None,
            json!({"folder": world.folder("caller"), "startup": startup}),
        )
        .await;
    let chat = made["result"]["session"]
        .as_str()
        .unwrap_or_else(|| panic!("{made}"))
        .to_owned();
    client
        .ask("session.attach", Some(&chat), json!({"after": 0}))
        .await;
    let settings = client.ask("session.settings", Some(&chat), json!({})).await;
    assert_eq!(settings["result"]["mode"], "plan");
    assert!(!settings.to_string().contains("caller-secret"));
    client.send(&chat, "what may you use").await;
    assert!(!offered(&world.provider.seen.recv_timeout(WAIT).unwrap()).is_empty());
    client.until(|frame| kind(frame, "turn.done")).await;
    let rejected = client
        .ask(
            "session.create",
            None,
            json!({"folder": world.folder("conflict"), "startup": {}, "mode": "plan"}),
        )
        .await;
    assert!(
        rejected["error"]["message"]
            .as_str()
            .unwrap()
            .contains("either")
    );
}

/// The terminal names the chat to resume twice: beside its startup options,
/// where the backend keeps two clients from resuming one chat at once, and
/// inside them, where the chat itself reads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_is_resumed_with_startup_options_as_the_terminal_asks_for_it() {
    let world = World::new();
    let folder = world.folder("w");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    client.send(&chat, "remember the word heron").await;
    client.until(|frame| kind(frame, "turn.done")).await;
    world.provider.asked();
    client.ask("session.close", Some(&chat), json!({})).await;
    client
        .until(|frame| frame["method"] == "session.ended")
        .await;

    let startup = protocol::StartupOptions {
        resume: protocol::Resume::Id(chat.clone()),
        model_env: protocol::ModelOverrides {
            base_url: Some(world.provider.url.clone()),
            model: Some("test-model".into()),
            api_key: Some(SECRET.into()),
            protocol: Some("open-ai-chat".into()),
            token_accounting: Some("adaptive".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let another = json!({"folder": folder, "startup": startup,
        "resume": "01ARZ3NDEKTSV4RRFFQ69G5FAV"});
    let refused = client.ask("session.create", None, another).await;
    let why = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(why.contains("not the one"), "{refused}");

    let asked = json!({"folder": folder, "startup": startup, "resume": chat});
    let resumed = client.ask("session.create", None, asked).await;
    assert_eq!(resumed["result"]["session"], chat.as_str(), "{resumed}");
    client
        .ask("session.attach", Some(&chat), json!({"after": 0}))
        .await;
    client.send(&chat, "what was the word").await;
    client.until(|frame| kind(frame, "turn.done")).await;
    let seen = world.provider.asked();
    assert!(
        seen.contains("remember the word heron") && seen.contains("what was the word"),
        "the resumed chat lost its history: {seen}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_force_stop_settles_all_viewers_before_another_turn_runs() {
    let world = World::new();
    let backend = world.backend();
    let (mut first, mut second) = (backend.connect().await, backend.connect().await);
    let chat = first.open(&world.folder("force-stop")).await;
    second.ask("session.attach", Some(&chat), json!({})).await;
    first.send(&chat, "HOLD the answer").await;
    world.provider.asked();
    let stopped = second.ask("turn.abort", Some(&chat), json!({})).await;
    assert_eq!(stopped["result"]["accepted"], true, "{stopped}");
    for viewer in [&mut first, &mut second] {
        viewer
            .until(|frame| kind(frame, "turn.abort_settled"))
            .await;
    }
    // Release only this test's held provider request; no old owner may resume
    // its output into the next turn.
    world.provider.release.send(()).unwrap();
    first.send(&chat, "a fresh turn").await;
    assert!(world.provider.asked().contains("a fresh turn"));
    let mut text = String::new();
    loop {
        let (_, frame) = first
            .until(|frame| kind(frame, "model.text") || kind(frame, "turn.done"))
            .await;
        if kind(&frame, "turn.done") {
            break;
        }
        text.push_str(frame["params"]["delta"].as_str().unwrap());
    }
    // The stopped message was never answered, so it arrives joined to this one.
    assert_eq!(text, "echo: HOLD the answer\n\na fresh turn");
}

/// The window removes a server for the folder, the shared host lets go of it at
/// once, and only then is each open chat told to look again. By then the server
/// is nobody's to remove, which is what was asked for and no failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_told_to_look_again_after_its_server_was_removed_does_not_fail() {
    let world = World::new();
    let folder = world.folder("w");
    let (url, _) = remote_mcp_server();
    std::fs::create_dir_all(world.home()).unwrap();
    let saved = format!("[mcp.hosted]\nurl = \"{url}\"\ntrust = \"trusted\"\n");
    std::fs::write(world.home().join("config.toml"), saved).unwrap();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    let hosted = |frame: &Value| {
        let said = &frame["params"]["frame"];
        said["method"] == "mcp.status"
            && said["params"]["servers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|server| server["server"] == "hosted" && server["state"] == "ready")
    };
    while !hosted(&client.next().await) {}

    let remove = json!({"method": "settings.mcp.remove", "params": {"id": "hosted"}});
    client
        .about(&folder, remove)
        .await
        .expect("the server is removed");
    // More than once: a first failure used to be met again on every later change.
    for _ in 0..2 {
        let looked = client
            .ask("extensions.reload", Some(&chat), json!({}))
            .await;
        assert!(looked["result"]["warnings"].is_array(), "{looked}");
    }
}

/// Saving a key leaves the config file as it was: only being told makes the host use the new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_saved_through_the_backend_reaches_the_shared_mcp_host_at_once() {
    use std::sync::atomic::Ordering::SeqCst;
    let world = World::new();
    let (url, connected) = remote_mcp_server();
    std::fs::create_dir_all(world.home()).unwrap();
    let config = format!("[mcp.hosted]\nurl = \"{url}\"\ntrust = \"trusted\"\nauth = \"bearer\"\n");
    std::fs::write(world.home().join("config.toml"), config).unwrap();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("w");

    for (round, key) in ["sk-zz-first-mcp-key", "sk-zz-second-mcp-key"]
        .into_iter()
        .enumerate()
    {
        let before = connected.load(SeqCst);
        let save = json!({"method": "settings.keys.set",
            "params": {"group": "mcp", "id": "hosted", "key": key}});
        client.about(&folder, save).await.expect("a key is saved");
        let deadline = Instant::now() + Duration::from_secs(20);
        while connected.load(SeqCst) == before {
            assert!(
                Instant::now() < deadline,
                "key {round} was saved and the host went on with the old one"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_backend_saves_keys_reaches_out_and_installs_without_showing_a_key() {
    let world = World::new();
    let folder = world.folder("w");
    let backend = world.backend();
    let mut client = backend.connect().await;
    let endpoint = world.provider.url.clone();

    // A model saved with its key through the backend: the key is kept and never shown.
    let profile = json!({"protocol": "open-ai-chat", "base_url": endpoint, "model": "keyed",
        "auth": "bearer", "max_ctx": 32768});
    let save = json!({"method": "settings.model.save",
        "params": {"name": "keyed", "profile": profile, "key": "sk-zz-model-key"}});
    client
        .about(&folder, save)
        .await
        .expect("a model is saved with its key");
    let keys = json!({"method": "settings.keys"});
    let held = client.about(&folder, keys.clone()).await;
    assert!(held.unwrap().to_string().contains(r#""present":true"#));

    // Replaced, then removed.
    let key = json!({"group": "model", "id": endpoint, "key": "sk-zz-second-key"});
    client
        .about(
            &folder,
            json!({"method": "settings.keys.set", "params": key}),
        )
        .await
        .expect("a key is replaced");
    let gone =
        json!({"method": "settings.keys.remove", "params": {"group": "model", "id": endpoint}});
    client
        .about(&folder, gone)
        .await
        .expect("the backend removes a key");
    let held = client.about(&folder, keys).await;
    assert!(!held.unwrap().to_string().contains(r#""present":true"#));

    // Discovery reaches the model's endpoint.
    let discover = json!({"method": "settings.model.discover", "params": {"profile": {
        "protocol": "open-ai-chat", "base_url": endpoint, "model": "any", "auth": "none"}}});
    let found = client.about(&folder, discover).await;
    assert_eq!(found.unwrap()["models"][0]["id"], "test-model");

    // An extension installed from a folder, then removed.
    let package = world.root.path().join("package");
    std::fs::create_dir_all(&package).unwrap();
    let manifest = "schema_version = 1\nid = \"dev.medha.review\"\nname = \"Review helpers\"\n\
        version = \"0.1.0\"\nmedha = \">=0.1.0, <0.2.0\"\n\n[[components]]\nkind = \"action\"\n\
        id = \"review\"\ntitle = \"Review\"\ndescription = \"Review the selected change\"\n\
        prompt = \"Review the selected change.\"\n";
    std::fs::write(package.join("plugin.toml"), manifest).unwrap();
    let install = json!({"method": "extensions.install", "params": {"source": package}});
    let installed = client
        .about(&folder, install)
        .await
        .expect("an extension is installed");
    assert_eq!(installed["id"], "dev.medha.review");
    let listed = client
        .about(&folder, json!({"method": "extensions.list"}))
        .await;
    assert!(listed.unwrap().to_string().contains("dev.medha.review"));
    let checked = client
        .about(&folder, json!({"method": "extensions.doctor"}))
        .await;
    assert!(checked.is_ok(), "{checked:?}");
    let remove = json!({"method": "extensions.remove", "params": {"id": "dev.medha.review"}});
    client
        .about(&folder, remove)
        .await
        .expect("an extension is removed");
    let listed = client
        .about(&folder, json!({"method": "extensions.list"}))
        .await;
    assert!(!listed.unwrap().to_string().contains("dev.medha.review"));

    // What cannot be done is refused, not accepted quietly.
    let refused = [
        json!({"method": "extensions.marketplace.add", "params": {"source": "/not/a/repository"}}),
        json!({"method": "extensions.enable", "params": {"id": "nobody"}}),
        json!({"method": "extensions.rollback", "params": {"id": "nobody"}}),
        json!({"method": "extensions.remove", "params": {"id": "nobody"}}),
        json!({"method": "settings.tools.save", "params": {"preset": "no-such-preset"}}),
        json!({"method": "settings.mcp.save", "params": {"args": []}}),
        json!({"method": "settings.mcp.remove", "params": {"id": "nobody"}}),
        json!({"method": "settings.model.remove", "params": {"name": "nobody"}}),
        json!({"method": "settings.keys.set", "params": {"group": "model", "id": "nobody", "key": "k"}}),
        json!({"method": "extensions.hooks.remove", "params": {"event": "nothing", "file": "none"}}),
    ];
    for request in refused {
        let from_backend = client.about(&folder, request.clone()).await;
        assert!(from_backend.is_err(), "{request} was accepted");
    }
    for key in [SECRET, "sk-zz-model-key", "sk-zz-second-key"] {
        assert!(!client.heard.contains(key), "{key} reached a client");
    }
}

/// The desktop can set what a person would otherwise edit by hand, and the rest of the file is left as written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn limits_are_saved_to_the_project_lock_through_the_backend() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("limits");
    let original = "# my note\n[tools]\npreset = \"full\"\n";
    std::fs::write(folder.join("medha.lock"), original).unwrap();
    let save = |key: &str, value: Value| json!({"method": "settings.budget.save", "params": {"key": key, "value": value}});
    client
        .about(&folder, save("tool_result_bytes", json!(9000)))
        .await
        .unwrap();
    client
        .about(&folder, save("max_cost_usd", json!(2.5)))
        .await
        .unwrap();
    let lock = std::fs::read_to_string(folder.join("medha.lock")).unwrap();
    assert!(lock.starts_with(original), "{lock}");
    assert!(lock.contains("tool_result_bytes = 9000"), "{lock}");
    let limits = client
        .about(&folder, json!({"method": "settings.budget"}))
        .await
        .unwrap();
    assert_eq!(limits["limits"]["tool_result_bytes"], 9000, "{limits}");
    assert_eq!(limits["limits"]["max_cost_usd"], 2.5, "{limits}");
    assert_eq!(limits["limits"]["max_wall_s"], Value::Null, "{limits}");

    // Clearing goes back to the automatic value, and leaves the rest alone.
    client
        .about(&folder, save("tool_result_bytes", Value::Null))
        .await
        .unwrap();
    let lock = std::fs::read_to_string(folder.join("medha.lock")).unwrap();
    assert!(!lock.contains("tool_result_bytes"), "{lock}");
    assert!(
        lock.contains("max_cost_usd = 2.5") && lock.starts_with(original),
        "{lock}"
    );

    for bad in [
        save("not_a_limit", json!(1)),
        save("max_turns", json!(0)),
        save("max_turns", json!(-1)),
        save("max_turns", json!(1.5)),
        save("max_cost_usd", json!("lots")),
    ] {
        assert!(client.about(&folder, bad.clone()).await.is_err(), "{bad}");
    }
    assert_eq!(
        std::fs::read_to_string(folder.join("medha.lock")).unwrap(),
        lock
    );
    // A chat opens with what was saved.
    client.open(&folder).await;
}

/// The desktop sets how many steps each agent may take, and a new agent stops there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steps_per_agent_are_saved_to_the_project_lock_and_bind_new_agents() {
    let world = World::new();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("agent-limits");
    let original = "# my note\n[agents]\nmax_depth = 1\n";
    std::fs::write(folder.join("medha.lock"), original).unwrap();
    std::fs::write(folder.join("notes.txt"), "local only\n").unwrap();
    let save = |value: Value| json!({"method": "settings.budget.save", "params": {"key": "agent_max_turns", "value": value}});
    let limits = client
        .about(&folder, json!({"method": "settings.budget"}))
        .await
        .unwrap();
    assert_eq!(
        limits["limits"]["agent_max_turns"],
        Value::Null,
        "unset shows the default: {limits}"
    );
    client.about(&folder, save(json!(2))).await.unwrap();
    let lock = std::fs::read_to_string(folder.join("medha.lock")).unwrap();
    assert!(
        lock.starts_with("# my note\n[agents]")
            && lock.contains("max_turns = 2")
            && lock.contains("max_depth = 1"),
        "{lock}"
    );
    let limits = client
        .about(&folder, json!({"method": "settings.budget"}))
        .await
        .unwrap();
    assert_eq!(limits["limits"]["agent_max_turns"], 2, "{limits}");
    for bad in [save(json!(0)), save(json!(1.5)), save(json!("many"))] {
        assert!(client.about(&folder, bad.clone()).await.is_err(), "{bad}");
    }

    let chat = client.open(&folder).await;
    let read = json!({"path": "notes.txt"});
    let objective = format!("SCRIPT\nread {read}\nread {read}\nread {read}");
    let spawn = json!({"name": "steps", "objective": objective, "wait": true});
    let raw = scripted(
        &mut client,
        &world,
        &chat,
        &[format!("agent_spawn {spawn}")],
    )
    .await;
    assert!(
        raw.contains(r#"\"status\":\"exhausted\""#),
        "the agent stops at the saved two steps: {raw}"
    );

    client.about(&folder, save(Value::Null)).await.unwrap();
    let lock = std::fs::read_to_string(folder.join("medha.lock")).unwrap();
    assert!(
        !lock.contains("max_turns") && lock.contains("max_depth = 1"),
        "{lock}"
    );
}

/// The desktop sets how long Medha waits for the person, its reviewer and its model server, in the person's own settings.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waits_are_saved_to_the_persons_settings_through_the_backend() {
    let world = World::new();
    std::fs::create_dir_all(world.home()).unwrap();
    let config = world.home().join("config.toml");
    std::fs::write(&config, "[agent]\nquestion_timeout = 120\n").unwrap();
    let backend = world.backend();
    let mut client = backend.connect().await;
    let folder = world.folder("waits");
    let save = |key: &str, value: Value| json!({"method": "settings.agent.save", "params": {"key": key, "value": value}});
    for (key, value) in [
        ("approval_timeout", 600),
        ("review_timeout", 45),
        ("server_waits", 0),
    ] {
        client
            .about(&folder, save(key, json!(value)))
            .await
            .unwrap();
    }
    let waits = client
        .about(&folder, json!({"method": "settings.agent"}))
        .await
        .unwrap();
    assert_eq!(
        waits["waits"],
        json!({"approval_timeout": 600, "question_timeout": 120, "review_timeout": 45, "server_waits": 0}),
        "{waits}"
    );
    // Clearing goes back to Medha's own default.
    client
        .about(&folder, save("question_timeout", Value::Null))
        .await
        .unwrap();
    let written = std::fs::read_to_string(&config).unwrap();
    assert!(!written.contains("question_timeout"), "{written}");
    assert!(written.contains("approval_timeout = 600"), "{written}");

    // A reviewer always has a limit, so it cannot be told to take no time or forever.
    for bad in [
        save("review_timeout", json!(0)),
        save("approval_timeout", json!(-1)),
        save("approval_timeout", json!(1.5)),
        save("identity", json!(1)),
    ] {
        assert!(client.about(&folder, bad.clone()).await.is_err(), "{bad}");
    }
    assert_eq!(std::fs::read_to_string(&config).unwrap(), written);
}

/// A new version of an output is linked by what the person's message names,
/// sent as data. The model reads which output in words and never sees an ID,
/// and nothing it writes back can name one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_about_an_output_links_its_reply_and_shows_the_model_no_id() {
    let world = World::new();
    let backend = world.backend();
    let folder = world.folder("revisions");
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    let list = json!({"method":"application.artifacts","params":{"session_id":chat}});
    let drawn = |body: &str| format!("drawn\n```mermaid\nflowchart LR\n{body}\n```");
    macro_rules! turn {
        ($params:expr) => {{
            let accepted = client.ask("message.send", Some(&chat), $params).await;
            assert!(accepted.get("error").is_none(), "{accepted}");
            let (_, shown) = client.until(|frame| kind(frame, "message.accepted")).await;
            let asked = world.provider.asked();
            client.until(|frame| kind(frame, "turn.done")).await;
            let listed = client.about(&folder, list.clone()).await.unwrap();
            // What every surface shows for this message is the person's own
            // words, live and again from saved history.
            assert_eq!(shown["params"]["content"], $params["content"], "{shown}");
            let saved = client
                .ask("session.presentation", Some(&chat), json!({}))
                .await;
            let saved: protocol::PresentationSnapshot =
                serde_json::from_value(saved["result"].clone()).unwrap();
            let last = saved.items.iter().rev().find_map(|item| match item {
                protocol::PresentationItem::User { text, about, .. } => {
                    Some((text.clone(), about.clone()))
                }
                _ => None,
            });
            assert_eq!(
                last,
                Some((
                    $params["content"].as_str().unwrap().to_owned(),
                    shown["params"]["about"].as_str().map(str::to_owned)
                )),
            );
            (
                asked,
                listed["revisions"].as_array().unwrap().clone(),
                shown["params"]["about"].clone(),
            )
        }};
    }

    let (_, records, label) = turn!(json!({"content": drawn("A-->B")}));
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(label.is_null(), "{label}");
    let first = records[0].clone();
    let about = json!({"artifact_id": first["artifact_id"], "revision_id": first["revision_id"]});

    let (asked, records, label) = turn!(json!({"content": drawn("A-->C"), "about": about}));
    assert_eq!(label, "Diagram");
    assert!(
        asked.contains("About the diagram you made earlier:"),
        "{asked}"
    );
    assert!(
        !asked.contains("medha-output") && !asked.contains("artifact"),
        "{asked}"
    );
    assert_eq!(records.len(), 2, "{records:?}");
    assert_eq!(records[1]["artifact_id"], first["artifact_id"]);
    assert_eq!(records[1]["predecessor"], first["revision_id"]);

    // An ordinary follow-up, and a reference to an output that does not exist.
    let (_, records, _) = turn!(json!({"content": drawn("X-->Y")}));
    assert_ne!(records[2]["artifact_id"], first["artifact_id"]);
    assert!(records[2]["predecessor"].is_null(), "{records:?}");
    let forged =
        json!({"artifact_id": "inline:someone-elses:diagram", "revision_id": first["revision_id"]});
    let (asked, records, label) = turn!(json!({"content": drawn("P-->Q"), "about": forged}));
    assert!(label.is_null(), "{label}");
    let latest = asked.rsplit(" | ").next().unwrap();
    assert!(!latest.contains("About the diagram"), "{latest}");
    assert_ne!(records[3]["artifact_id"], first["artifact_id"]);
    assert!(records[3]["predecessor"].is_null(), "{records:?}");

    let malformed = client
        .ask(
            "message.send",
            Some(&chat),
            json!({"content": "x", "about": "the first one"}),
        )
        .await;
    assert!(malformed.get("error").is_some(), "{malformed}");

    // A fresh backend rebuilds the chat from its log alone: the same words,
    // the same label, and the same link.
    drop(client);
    let mut backend = backend;
    backend.child.kill().unwrap();
    backend.child.wait().unwrap();
    drop(backend);
    let backend = world.backend();
    let mut client = backend.connect().await;
    let resumed = client.create(&folder, Some(&chat)).await;
    assert_eq!(resumed["result"]["session"], chat.as_str(), "{resumed}");
    client
        .ask("session.attach", Some(&chat), json!({"after": 0}))
        .await;
    let saved = client
        .ask("session.presentation", Some(&chat), json!({}))
        .await;
    let saved: protocol::PresentationSnapshot =
        serde_json::from_value(saved["result"].clone()).unwrap();
    let said: Vec<(String, Option<String>)> = saved
        .items
        .iter()
        .filter_map(|item| match item {
            protocol::PresentationItem::User { text, about, .. } => {
                Some((text.clone(), about.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        said,
        vec![
            (drawn("A-->B"), None),
            (drawn("A-->C"), Some("Diagram".to_owned())),
            (drawn("X-->Y"), None),
            (drawn("P-->Q"), None),
        ]
    );
    let listed = client.about(&folder, list).await.unwrap();
    assert_eq!(listed["revisions"][1]["predecessor"], first["revision_id"]);
}

/// A model that sends a drawing's elements as a list, where the server's
/// schema takes JSON text, still draws: the call is repaired before it is sent,
/// and the server receives exactly what it asked for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_list_sent_where_a_server_takes_text_is_repaired_before_the_call() {
    let world = World::new();
    let drawing = DrawingServer::start();
    std::fs::create_dir_all(world.home()).unwrap();
    std::fs::write(
        world.home().join("config.toml"),
        format!(
            "[mcp.drawing]\nurl = \"{}\"\ntrust = \"trusted\"\n",
            drawing.url
        ),
    )
    .unwrap();
    let backend = world.backend();
    let folder = world.folder("repaired");
    let mut client = backend.connect().await;
    let chat = client.open(&folder).await;
    client
        .until(|frame| {
            frame["method"] == "mcp.status"
                && frame["params"]["servers"]
                    .as_array()
                    .is_some_and(|servers| {
                        servers.iter().any(|server| {
                            server["server"] == "drawing" && server["state"] == "ready"
                        })
                    })
        })
        .await;
    let screens = client.ask("mcp.screens", Some(&chat), json!({})).await;
    let offered = &screens["result"]["tools"][0];
    assert_eq!(offered["text_fields"], json!(["elements"]), "{screens}");

    let accepted = client
        .send(&chat, "DRAWLIST [{\"id\":\"shape\",\"x\":7}]")
        .await;
    assert!(accepted.get("error").is_none(), "{accepted}");
    let (_, approval) = client.until(|frame| frame["method"] == "approval").await;
    let allowed = client
        .ask(
            "approval.respond",
            Some(&chat),
            json!({"gate_id":approval["params"]["gate_id"],"approve":true}),
        )
        .await;
    assert_eq!(allowed["result"]["accepted"], true, "{allowed}");
    client.until(|frame| kind(frame, "turn.done")).await;
    let list = json!({"method":"application.artifacts","params":{"session_id":chat}});
    let saved = client.about(&folder, list).await.unwrap();
    let drawn = &saved["revisions"][0]["screen"];
    let sent: Value = serde_json::from_str(
        drawn["input"]["elements"]
            .as_str()
            .unwrap_or_else(|| panic!("the call records the text the server was sent: {drawn}")),
    )
    .unwrap();
    assert_eq!(sent[0]["x"], 7, "{drawn}");
    assert_eq!(
        drawn["result"]["structuredContent"]["checkpointId"], "scene-1",
        "the server parsed the text it was sent: {drawn}"
    );
    // The request after the call carries its result back to the model.
    let _call = world.provider.seen.recv_timeout(WAIT).unwrap();
    let after = world.provider.seen.recv_timeout(WAIT).unwrap();
    let result = after["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .map(|message| message["content"].to_string())
        .unwrap_or_default();
    assert!(
        result.contains("was sent as an array and passed as a string"),
        "the model is told what was changed: {result}"
    );
}
