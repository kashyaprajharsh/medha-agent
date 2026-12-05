//! One connected client: its requests to the backend, and its requests to the
//! chats it has attached to. It may only speak to a chat it is attached to.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::session::{KEPT_FRAMES, Session};
use crate::{Backend, Chats, Failure, refused};

/// Room for a full replay and then some; a client further behind than this is dropped.
const QUEUE: usize = KEPT_FRAMES + 1024;
/// How long a deleted chat can be brought back, from any app, before it is gone.
const UNDO: std::time::Duration = std::time::Duration::from_secs(8);

/// What may wait for one client, in bytes: a full replay, the largest answer, and room beside them.
pub(crate) const QUEUED_BYTES: usize = 4 * wire::MAX_FRAME;
pub(crate) const TOO_LARGE: &str = "the answer is too large to send at once";

#[derive(Clone)]
pub(crate) struct Client {
    pub(crate) id: u64,
    out: mpsc::Sender<Queued>,
    waiting: Arc<AtomicUsize>,
    dropped: CancellationToken,
    /// The streamed piece last queued, which a next piece of the same kind joins while it is unsent.
    open_piece: Arc<Mutex<Option<OpenPiece>>>,
}

/// What waits to be written to a client.
enum Queued {
    Line(Arc<str>),
    /// Taken by the writer when it is written; until then later pieces of the same kind join it.
    Piece(Arc<Mutex<Option<Piece>>>),
}

struct Piece {
    event: Value,
    bytes: usize,
}

struct OpenPiece {
    joins: String,
    piece: Arc<Mutex<Option<Piece>>>,
}

/// What a streamed text or reasoning piece may join: one of the same chat, stream, kind and source.
fn joins(event: &Value) -> Option<String> {
    let params = &event["params"];
    let said = &params["frame"]["params"];
    if params["frame"]["method"] != "event"
        || !matches!(
            said["kind"].as_str(),
            Some("model.text" | "model.reasoning")
        )
        || !said["delta"].is_string()
    {
        return None;
    }
    let mut rest = said.clone();
    rest.as_object_mut()?.remove("delta");
    Some(format!(
        "{}\n{}\n{rest}",
        params["session"], params["stream"]
    ))
}

impl Client {
    /// Never waits: a client that cannot keep up, by frames or by bytes, is
    /// disconnected, and may come back with its cursor.
    pub(crate) fn send(&self, line: Arc<str>) -> bool {
        let mut open = self.open_piece();
        // Anything else ends the piece that was open, so nothing is joined across it.
        *open = None;
        let bytes = line.len();
        let sent = self.room(bytes) && self.out.try_send(Queued::Line(line)).is_ok();
        if !sent {
            self.fall_behind(bytes);
        }
        sent
    }

    /// A chat's event. A text or reasoning piece joins the one before it while that is still
    /// unsent, so a reply streamed faster than this client reads takes no more frames than it can hold.
    pub(crate) fn send_event(&self, event: &Value, line: Arc<str>) -> bool {
        let Some(joins) = joins(event) else {
            return self.send(line);
        };
        let mut open = self.open_piece();
        if let Some(waiting) = open.as_ref().filter(|open| open.joins == joins) {
            let mut piece = waiting.piece.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(piece) = piece.as_mut() {
                let delta = event["params"]["frame"]["params"]["delta"]
                    .as_str()
                    .unwrap_or_default();
                if !self.room(delta.len()) {
                    self.fall_behind(delta.len());
                    return false;
                }
                if let Value::String(said) = &mut piece.event["params"]["frame"]["params"]["delta"]
                {
                    said.push_str(delta);
                }
                piece.event["params"]["seq"] = event["params"]["seq"].clone();
                piece.bytes += delta.len();
                return true;
            }
        }
        let bytes = line.len();
        let piece = Arc::new(Mutex::new(Some(Piece {
            event: event.clone(),
            bytes,
        })));
        let sent = self.room(bytes) && self.out.try_send(Queued::Piece(piece.clone())).is_ok();
        if !sent {
            *open = None;
            self.fall_behind(bytes);
            return false;
        }
        *open = Some(OpenPiece { joins, piece });
        true
    }

    fn open_piece(&self) -> std::sync::MutexGuard<'_, Option<OpenPiece>> {
        self.open_piece
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn room(&self, bytes: usize) -> bool {
        self.waiting.fetch_add(bytes, Ordering::Relaxed) + bytes <= QUEUED_BYTES
    }

    fn fall_behind(&self, bytes: usize) {
        let behind = self.waiting.fetch_sub(bytes, Ordering::Relaxed) - bytes;
        if !self.dropped.is_cancelled() {
            tracing::warn!(
                client = self.id,
                behind_bytes = behind,
                "client dropped for falling behind"
            );
        }
        self.dropped.cancel();
    }

    /// An answer no client could read is refused in a few words, not sent to break its connection.
    pub(crate) fn reply(&self, id: Option<Value>, outcome: Result<Value, Failure>) {
        let Some(id) = id else { return };
        let failed = |(code, message): Failure| json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } });
        let frame = match outcome {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(failure) => failed(failure),
        };
        let mut line = frame.to_string();
        if line.len() >= wire::MAX_FRAME {
            line = failed(refused(TOO_LARGE)).to_string();
        }
        line.push('\n');
        self.send(line.into());
    }
}

pub(crate) async fn serve<C, R, W>(backend: &Arc<Backend<C>>, reader: R, mut writer: W)
where
    C: Chats,
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out, mut queued) = mpsc::channel::<Queued>(QUEUE);
    let me = Client {
        id: backend.clients.fetch_add(1, Ordering::Relaxed),
        out,
        waiting: Arc::default(),
        dropped: CancellationToken::new(),
        open_piece: Arc::default(),
    };
    let writing = tokio::spawn({
        let (dropped, waiting) = (me.dropped.clone(), Arc::clone(&me.waiting));
        async move {
            let writes = async {
                while let Some(queued) = queued.recv().await {
                    let (line, bytes) = match queued {
                        Queued::Line(line) => {
                            let bytes = line.len();
                            (line, bytes)
                        }
                        Queued::Piece(piece) => {
                            let taken = piece.lock().unwrap_or_else(PoisonError::into_inner).take();
                            let Some(Piece { event, bytes }) = taken else {
                                continue;
                            };
                            (crate::session::line(&event), bytes)
                        }
                    };
                    let sent = writer.write_all(line.as_bytes()).await.is_ok()
                        && writer.flush().await.is_ok();
                    waiting.fetch_sub(bytes, Ordering::Relaxed);
                    if !sent {
                        break;
                    }
                }
            };
            // A write to a client that stopped reading must not outlive its being dropped.
            tokio::select! {
                () = writes => {}
                () = dropped.cancelled() => {}
            }
            dropped.cancel();
        }
    });
    let mut reader = BufReader::new(reader);
    let mut leaving = Leaving {
        backend: Arc::clone(backend),
        me: me.clone(),
        attached: HashSet::new(),
        tied: Tied::default(),
    };
    {
        let mut activity = backend
            .activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        activity.clients.insert(me.id, Arc::clone(&me.waiting));
        activity.listeners.insert(me.id, me.clone());
    }
    loop {
        let frame = tokio::select! {
            () = backend.stopping() => break,
            () = me.dropped.cancelled() => break,
            frame = wire::read_frame(&mut reader) => frame,
        };
        let Some(frame) = frame else { break };
        let tied = leaving.tied.clone();
        handle(backend, &me, &mut leaving.attached, &tied, frame).await;
    }
    drop(leaving);
    let _ = writing.await;
}

/// What a client leaves behind is cleared however its serving ends, a request that panics included.
struct Leaving<C: Chats> {
    backend: Arc<Backend<C>>,
    me: Client,
    attached: HashSet<String>,
    tied: Tied,
}

impl<C: Chats> Drop for Leaving<C> {
    fn drop(&mut self) {
        {
            let mut activity = self
                .backend
                .activity
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            activity.clients.remove(&self.me.id);
            activity.listeners.remove(&self.me.id);
            activity.last_busy = std::time::Instant::now();
        }
        for id in self.attached.drain() {
            if let Ok(session) = self.backend.find(&id) {
                session.detach(self.me.id);
            }
        }
        // Chats may still hold this client for answers it will never read.
        self.me.dropped.cancel();
        self.tied.close();
    }
}

/// Starts belong to their creating client until abandoned or disconnected.
/// Only chats tied to viewers end on disconnect; independently owned jobs
/// retain their lifetime. Every start can be abandoned while unwatched.
#[derive(Clone, Default)]
struct Tied(Arc<Mutex<Vec<Started>>>);

struct Started {
    chat: Weak<Session>,
    tied: bool,
}

impl Tied {
    fn add(&self, session: &Arc<Session>, tied_to_viewers: bool) {
        if tied_to_viewers {
            session.tie();
        }
        let mut tied = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        tied.retain(|start| start.chat.strong_count() > 0);
        tied.push(Started {
            chat: Arc::downgrade(session),
            tied: tied_to_viewers,
        });
    }

    fn close(&self) {
        let tied = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        for session in tied
            .iter()
            .filter(|start| start.tied)
            .filter_map(|start| start.chat.upgrade())
        {
            session.close_once_its_starter_left();
        }
    }

    /// A late start is this creator's to retire only while nobody follows it.
    /// The pointer check prevents reuse of its durable id granting authority
    /// over a later incarnation started by another client.
    fn abandon(&self, session: &Arc<Session>) -> Result<Value, String> {
        let created = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if !created.iter().any(|start| {
            start
                .chat
                .upgrade()
                .is_some_and(|own| Arc::ptr_eq(&own, session))
        }) {
            return Err("only the client that created this chat can abandon its start".into());
        }
        Ok(json!({"abandoned": session.close_if_unwatched()}))
    }
}

/// Deletes a held chat once it can no longer be brought back, and tells every app either way.
fn delete_later<C: Chats>(backend: &Arc<Backend<C>>, frame: &Value) {
    let (backend, folder) = (Arc::clone(backend), frame["folder"].clone());
    let chat = frame["params"]["session"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    tokio::spawn(async move {
        tokio::time::sleep(UNDO).await;
        match backend.chats.delete_held_chat(&chat).await {
            Ok(false) => return,
            Ok(true) => tracing::info!(chat, "chat deleted"),
            Err(error) => tracing::warn!(chat, error, "chat could not be deleted and is back"),
        }
        backend.announce(&folder);
    });
}

async fn handle<C: Chats>(
    backend: &Arc<Backend<C>>,
    me: &Client,
    attached: &mut HashSet<String>,
    tied: &Tied,
    mut frame: Value,
) {
    let id = frame.get("id").cloned();
    let Some(method) = frame
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    let named = frame
        .as_object_mut()
        .and_then(|frame| frame.remove("session"))
        .and_then(|session| session.as_str().map(str::to_owned));
    let session = |needed: &str| {
        let id = named
            .as_deref()
            .ok_or_else(|| (-32602, format!("{needed} needs a session")))?;
        backend.find(id)
    };
    // These can take long, so the client's other requests are not held behind them.
    let about_folder = named.is_none() && frame.get("folder").is_some();
    if method == "session.create" || about_folder {
        let work = match backend.admit_work() {
            Ok(work) => work,
            Err(error) => {
                me.reply(id, Err(error));
                return;
            }
        };
        let (backend, me, tied) = (Arc::clone(backend), me.clone(), tied.clone());
        tokio::spawn(async move {
            let _work = work;
            let outcome = match about_folder {
                true if method == "folder.history.delete" => {
                    backend.let_closing_end(None).await;
                    let deleted = backend.chats.delete_history(&frame).await;
                    if deleted.is_ok() {
                        backend.announce(&frame["folder"]);
                    }
                    deleted.map_err(refused)
                }
                true if method == "chats.delete" => {
                    backend
                        .let_closing_end(frame["params"]["session"].as_str())
                        .await;
                    let held = backend.chats.hold_chat(&frame).await;
                    if held.is_ok() {
                        backend.announce(&frame["folder"]);
                        delete_later(&backend, &frame);
                    }
                    held.map_err(refused)
                }
                true if method == "chats.restore" => {
                    let chat = frame["params"]["session"].as_str().unwrap_or_default();
                    match backend.chats.release_chat(chat).await {
                        Ok(true) => {
                            backend.announce(&frame["folder"]);
                            Ok(json!({"restored": true}))
                        }
                        Ok(false) => Err(refused("This chat can no longer be brought back.")),
                        Err(error) => Err(refused(error)),
                    }
                }
                true => {
                    let answer = backend.chats.about_folder(&frame).await;
                    // A pin is every app's, so every app is told.
                    if method == "chats.pin" && answer.is_ok() {
                        backend.announce(&frame["folder"]);
                    }
                    answer.map_err(refused)
                }
                false => backend.create(&frame["params"]).await,
            };
            let made = outcome
                .as_ref()
                .ok()
                .and_then(|made| made["session"].as_str());
            if let Some(session) = made.and_then(|id| backend.find(id).ok()) {
                tied.add(&session, frame["params"]["ends_with_client"] == true);
                // The client may have gone while its chat was starting.
                if me.dropped.is_cancelled() {
                    tied.close();
                }
                backend.announce(&frame["params"]["folder"]);
            }
            me.reply(id, outcome);
        });
        return;
    }
    // A request that names a chat is the chat's, whatever it is called, unless it is about attaching.
    let outcome = match method.as_str() {
        "hello" if named.is_none() => Ok(backend.identity()),
        "backend.status" if named.is_none() => Ok(backend.status()),
        "backend.prepare_upgrade" if named.is_none() => {
            backend.upgrade(frame["params"]["build"].as_str())
        }
        "session.list" if named.is_none() => Ok(backend.list()),
        "session.attach" => session("session.attach").and_then(|session| {
            let result = session
                .attach(
                    me,
                    frame["params"]["after"].as_u64(),
                    frame["params"]["stream"].as_str(),
                )
                .map_err(refused)?;
            attached.insert(session.id.clone());
            Ok(result)
        }),
        "session.abandon" => {
            session("session.abandon").and_then(|session| tied.abandon(&session).map_err(refused))
        }
        "session.detach" => session("session.detach").map(|session| {
            attached.remove(&session.id);
            session.detach(me.id);
            json!({ "detached": true })
        }),
        "session.close" => match session("session.close") {
            Ok(session) if session.heard_by(me.id) => {
                session.close();
                Ok(json!({ "closing": true }))
            }
            Ok(_) => Err(refused("attach to the session first")),
            Err(error) => Err(error),
        },
        "cancel" | "interrupt" => match session("a request to a chat") {
            Ok(session) if session.heard_by(me.id) && session.cancel_turn() => {
                Ok(json!({"cancelled": true}))
            }
            Ok(session) if session.heard_by(me.id) => match session.forward(me, frame) {
                Ok(()) => return,
                Err(error) => Err(refused(error)),
            },
            Ok(_) => Err(refused("attach to the session first")),
            Err(error) => Err(error),
        },
        "turn.cancel" => match session("turn.cancel") {
            Ok(session) if session.heard_by(me.id) => {
                match serde_json::from_value::<protocol::CancelTurn>(frame["params"].clone()) {
                    Ok(target) if session.cancel_numbered_turn(target.turn) => {
                        Ok(json!({"cancelled":true}))
                    }
                    Ok(_) => match session.forward(me, frame) {
                        Ok(()) => return,
                        Err(error) => Err(refused(error)),
                    },
                    Err(_) => Err(refused("A valid turn number is required")),
                }
            }
            Ok(_) => Err(refused("attach to the session first")),
            Err(error) => Err(error),
        },
        "turn.abort" => match session("turn.abort") {
            Ok(session) if session.heard_by(me.id) => Ok(json!({"accepted": session.abort_turn()})),
            Ok(_) => Err(refused("attach to the session first")),
            Err(error) => Err(error),
        },
        _ => match session("a request to a chat") {
            Ok(session) if session.heard_by(me.id) => {
                match session.forward(me, frame) {
                    // The chat answers; its answer is routed back to this client.
                    Ok(()) => return,
                    Err(error) => Err(refused(error)),
                }
            }
            Ok(_) => Err(refused("attach to the session first")),
            Err(error) => Err(error),
        },
    };
    me.reply(id, outcome);
}
