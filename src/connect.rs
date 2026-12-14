//! What an agent needs to reach the running hub without its token in a config file.
//!
//! `mcp-hub connect` speaks MCP on stdin/stdout and forwards every message to the hub over
//! HTTP; `mcp-hub headers` prints the HTTP headers for agents that can ask a command for
//! them. Both read the token from the keyring.
//!
//! The hub keeps no sessions, so it cannot tell an agent that its tools changed, as when a
//! slow server's tools arrive after a restart. `connect` can: every answer of the hub says
//! which version of the tool list it has, and while servers are still starting `connect`
//! asks again every few seconds.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::task::AbortHandle;

use crate::TOKEN_KEY;
use crate::config::Config;
use crate::http::{END_SESSION_PATH, PENDING_HEADER, TOOLS_HEADER};
use crate::hub::{CLIENT_HEADER, FOLDER_HEADER, SESSION_HEADER, SKIP_HEADER, TOOLS_META};
use crate::secrets::SecretStore;

/// Sent on requests after `initialize`, as an HTTP client would, and on every request of an
/// agent that speaks MCP 2026-07-28, with its version.
const PROTOCOL_VERSION: &str = "MCP-Protocol-Version";
/// From MCP 2026-07-28 on, HTTP requests say their method and what they name in headers too.
const METHOD_HEADER: &str = "Mcp-Method";
const NAME_HEADER: &str = "Mcp-Name";
/// In a request's `_meta` from MCP 2026-07-28 on: the version it speaks, and who sends it.
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT: &str = "io.modelcontextprotocol/clientInfo";
/// On every message of a `subscriptions/listen` stream: the id of the request that opened it.
const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";
/// How long a request waits for a hub that is not listening, as while it restarts.
const HUB_DOWN_TRIES: u32 = 6;
/// How often to ask the hub while some of its servers have yet to list their tools.
const POLL_EVERY: Duration = Duration::from_secs(2);
/// And for how long at most.
const POLL_FOR: Duration = Duration::from_secs(120);
const LIST_CHANGED: &[u8] = br#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#;

async fn token(store: &SecretStore) -> Result<String> {
    store
        .get(TOKEN_KEY)
        .await?
        .context("no hub token in the keyring yet (run \"mcp-hub token\")")
}

/// The servers to leave out for an agent in this environment: those whose `skipWhenEnv`
/// variable `is_set`.
pub fn skipped(config: &Config, is_set: impl Fn(&str) -> bool) -> Vec<String> {
    let skip = |s: &&crate::config::ServerConfig| s.skip_when_env.as_deref().is_some_and(&is_set);
    let servers = config.servers.iter().filter(skip);
    servers.map(|s| s.name.clone()).collect()
}

/// Whether environment variable `name` is set to something.
pub fn env_is_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

/// Which pid namespace this process is in, so that the hub knows whether it can check on a
/// process by its pid: a number on Linux, "0" elsewhere.
pub fn pid_namespace() -> &'static str {
    static NAMESPACE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAMESPACE.get_or_init(|| {
        // "pid:[4026531836]"
        let link = std::fs::read_link("/proc/self/ns/pid").unwrap_or_default();
        let digits: String = link
            .to_string_lossy()
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        if digits.is_empty() {
            "0".into()
        } else {
            digits
        }
    })
}

/// A name for this agent session, as "<pid>.<pid namespace>.<random>": the hub gives it its
/// own copies of the `perAgent` servers, and stops them once this process is gone.
pub fn session_id() -> String {
    let mut bytes = [0u8; 8];
    let _ = getrandom::fill(&mut bytes);
    let random: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}.{}.{random}", std::process::id(), pid_namespace())
}

/// This process's working directory, encoded for [`FOLDER_HEADER`].
fn working_folder() -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    let dir = std::env::current_dir().ok()?;
    Some(crate::hub::encode_folder(dir.as_os_str().as_bytes()))
}

/// The HTTP headers an agent has to send to the hub: the token, the servers to `skip`, and
/// whether it wants tool search (when [`crate::search::ENV`] is set).
pub async fn headers(store: &SecretStore, skip: &[String]) -> Result<Vec<(&'static str, String)>> {
    let mut headers = vec![("Authorization", format!("Bearer {}", token(store).await?))];
    if !skip.is_empty() {
        headers.push((SKIP_HEADER, skip.join(",")));
    }
    let search = std::env::var(crate::search::ENV).unwrap_or_default();
    if !matches!(search.trim(), "" | "0" | "false" | "no" | "off") {
        headers.push((crate::search::HEADER, "1".into()));
    }
    Ok(headers)
}

type Headers = Vec<(&'static str, String)>;

struct Bridge<W> {
    url: String,
    /// See [`session_id`].
    session: String,
    /// The folder the agent works in, encoded for [`FOLDER_HEADER`]: this process's working
    /// directory, as the agent started it there.
    folder: Option<String>,
    http: reqwest::Client,
    store: SecretStore,
    skip: Vec<String>,
    headers: Mutex<Vec<(&'static str, String)>>,
    /// The version the hub and the agent agreed on, once they have.
    protocol: Mutex<Option<String>>,
    /// What the agent called itself when it opened the session, for the hub's record.
    agent: Mutex<Option<String>>,
    output: tokio::sync::Mutex<W>,
    /// The requests being forwarded, by id, so that a cancelled one can be dropped.
    running: Mutex<HashMap<String, AbortHandle>>,
    /// The version of the tool list the agent has, once it asked for one.
    listed: Mutex<Option<String>>,
    /// Whether it is asking the hub again until all servers listed their tools.
    polling: AtomicBool,
    /// The agent opened the session the old way (`initialize`): it takes a change of tools
    /// whenever it comes. One that speaks MCP 2026-07-28 is told only on a subscription.
    initialized: AtomicBool,
    /// The agent's `subscriptions/listen` requests for tool changes, by id: the bridge
    /// answers them itself, as the hub keeps no stream open.
    subscriptions: Mutex<Vec<Value>>,
}

/// The hub's answer to one message.
struct Answer {
    body: Option<Vec<u8>>,
    /// Which version of the tool list the hub has ([`TOOLS_HEADER`]).
    tools: Option<String>,
    /// How many servers have yet to list their tools.
    pending: usize,
}

/// The headers an HTTP client of MCP 2026-07-28 sends with `message`: its version, method and
/// what it names. None for a message of an older version, which carries no version of its own.
fn modern_headers(message: &Value) -> Vec<(&'static str, String)> {
    let Some(version) = message["params"]["_meta"][META_VERSION].as_str() else {
        return Vec::new();
    };
    let Some(method) = message["method"].as_str() else {
        return Vec::new();
    };
    let mut headers = vec![
        (PROTOCOL_VERSION, version.to_owned()),
        (METHOD_HEADER, method.to_owned()),
    ];
    let named = match method {
        "tools/call" | "prompts/get" => Some("name"),
        "resources/read" | "resources/subscribe" | "resources/unsubscribe" => Some("uri"),
        "tasks/get" | "tasks/update" | "tasks/cancel" => Some("taskId"),
        _ => None,
    };
    if let Some(name) = named.and_then(|key| message["params"][key].as_str()) {
        headers.push((NAME_HEADER, header_value(name)));
    }
    headers
}

/// `value` as a header value: as it is, or in Base64 between `=?base64?` and `?=` if it has
/// characters a header cannot carry, or would be taken for that.
fn header_value(value: &str) -> String {
    use base64::Engine;
    let edges = [value.chars().next(), value.chars().last()];
    let unsafe_edge = edges.iter().any(|c| matches!(c, Some(' ' | '\t')));
    let unsafe_char = value.chars().any(|c| !(' '..='~').contains(&c));
    let looks_encoded = value.starts_with("=?base64?") && value.ends_with("?=");
    if unsafe_edge || unsafe_char || looks_encoded {
        let encoded = base64::engine::general_purpose::STANDARD.encode(value);
        format!("=?base64?{encoded}?=")
    } else {
        value.to_owned()
    }
}

/// What to tell the agent when its request could not be forwarded.
fn failure(id: &Value, message: String) -> Vec<u8> {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": message}})
        .to_string()
        .into_bytes()
}

impl<W: AsyncWrite + Unpin + Send + 'static> Bridge<W> {
    async fn write(&self, mut line: Vec<u8>) {
        // One message per line: a body that spans several is written again as one.
        if line.contains(&b'\n') {
            match serde_json::from_slice::<Value>(&line) {
                Ok(value) => line = value.to_string().into_bytes(),
                Err(_) => line.retain(|b| *b != b'\n' && *b != b'\r'),
            }
        }
        line.push(b'\n');
        let mut output = self.output.lock().await;
        let _ = output.write_all(&line).await;
        let _ = output.flush().await;
    }

    /// POST one message to the hub, with `extra` headers. No body when the hub has nothing
    /// to answer.
    async fn post(&self, body: &str, extra: &[(&'static str, String)]) -> Result<Answer, String> {
        let mut reloaded = false;
        let mut tries = 0;
        loop {
            let mut request = self
                .http
                .post(&self.url)
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream")
                .body(body.to_owned());
            for (name, value) in self.headers.lock().unwrap().iter() {
                request = request.header(*name, value);
            }
            let modern = extra.iter().any(|(name, _)| *name == PROTOCOL_VERSION);
            if let Some(version) = self.protocol.lock().unwrap().as_ref()
                && !modern
            {
                request = request.header(PROTOCOL_VERSION, version);
            }
            for (name, value) in extra {
                request = request.header(*name, value);
            }
            if let Some(agent) = self.agent.lock().unwrap().as_ref() {
                request = request.header(CLIENT_HEADER, agent);
            }
            request = request.header(SESSION_HEADER, &self.session);
            if let Some(folder) = &self.folder {
                request = request.header(FOLDER_HEADER, folder);
            }
            let response = match request.send().await {
                Ok(response) => response,
                Err(e) if e.is_connect() && tries < HUB_DOWN_TRIES => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                Err(e) if e.is_connect() => {
                    return Err(format!("mcp-hub is not running at {}", self.url));
                }
                Err(e) => return Err(format!("mcp-hub did not answer: {e}")),
            };
            let status = response.status().as_u16();
            // The token was rotated since this started: read the new one, once.
            if status == 401 && !reloaded {
                reloaded = true;
                if let Ok(fresh) = headers(&self.store, &self.skip).await {
                    *self.headers.lock().unwrap() = fresh;
                    continue;
                }
            }
            let header = |name| {
                let value = response.headers().get(name)?;
                value.to_str().ok().map(str::to_owned)
            };
            let event_stream =
                header("content-type").is_some_and(|v| v.starts_with("text/event-stream"));
            let tools = header(TOOLS_HEADER);
            let pending = header(PENDING_HEADER).and_then(|n| n.parse().ok());
            let body = response
                .bytes()
                .await
                .map_err(|e| format!("mcp-hub did not answer: {e}"))?;
            let answer = |body| Answer {
                body,
                tools,
                pending: pending.unwrap_or(0),
            };
            return match status {
                200 if event_stream => Ok(answer(last_event(&body))),
                200 => Ok(answer(Some(body.to_vec()))),
                202 | 204 => Ok(answer(None)),
                401 => Err(
                    "mcp-hub refused the token: restart it after \"mcp-hub token --rotate\"".into(),
                ),
                _ => Err(format!(
                    "mcp-hub answered {status}: {}",
                    String::from_utf8_lossy(&body[..body.len().min(300)]).trim()
                )),
            };
        }
    }

    async fn request(self: &Arc<Self>, id: Value, method: &str, body: String, extra: Headers) {
        let (mut answer, tools, pending) = match self.post(&body, &extra).await {
            Ok(Answer {
                body: Some(body),
                tools,
                pending,
            }) => (body, tools, pending),
            Ok(_) => return,
            Err(message) => (failure(&id, message), None, 0),
        };
        let opening = matches!(method, "initialize" | "server/discover");
        if opening && let Ok(mut value) = serde_json::from_slice::<Value>(&answer) {
            if method == "initialize"
                && let Some(version) = value["result"]["protocolVersion"].as_str()
            {
                *self.protocol.lock().unwrap() = Some(version.to_owned());
                self.initialized.store(true, Ordering::Release);
            }
            // This bridge, not the hub, tells the agent when the tools change.
            if let Some(capabilities) = value["result"]["capabilities"].as_object_mut() {
                let tools = capabilities.entry("tools").or_insert_with(|| json!({}));
                if let Some(tools) = tools.as_object_mut() {
                    tools.insert("listChanged".into(), true.into());
                }
                answer = value.to_string().into_bytes();
            }
        }
        if method != "tools/list" {
            self.write(answer).await;
            return self.compare(tools).await;
        }
        // The version of the list itself, rather than the one when the request came in.
        let value = serde_json::from_slice::<Value>(&answer).ok();
        let exact = value
            .as_ref()
            .and_then(|v| v["result"]["_meta"][TOOLS_META].as_str());
        let tools = exact.map(str::to_owned).or(tools);
        self.write(answer).await;
        if tools.is_some() {
            *self.listed.lock().unwrap() = tools;
            if pending > 0 {
                self.poll();
            }
        }
    }

    /// Answer a `subscriptions/listen` request: the bridge keeps it, and tells the agent on it
    /// when the tools change. Only that: the hub has nothing else to tell.
    async fn listen(&self, id: Value, message: &Value) {
        let wanted = &message["params"]["notifications"];
        let tools = wanted["toolsListChanged"].as_bool() == Some(true);
        let notifications = if tools {
            json!({"toolsListChanged": true})
        } else {
            json!({})
        };
        let ack = json!({
            "jsonrpc": "2.0",
            "method": "notifications/subscriptions/acknowledged",
            "params": {"_meta": {META_SUBSCRIPTION: id}, "notifications": notifications},
        });
        if tools {
            self.subscriptions.lock().unwrap().push(id);
        }
        self.write(ack.to_string().into_bytes()).await;
    }

    /// Tell the agent that the tools changed: on each of its subscriptions, or, for an agent
    /// of an older version, as a notification of its own.
    async fn tools_changed(&self) {
        let subscriptions = self.subscriptions.lock().unwrap().clone();
        for id in subscriptions {
            let message = json!({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed",
                "params": {"_meta": {META_SUBSCRIPTION: id}},
            });
            self.write(message.to_string().into_bytes()).await;
        }
        if self.initialized.load(Ordering::Acquire) {
            self.write(LIST_CHANGED.to_vec()).await;
        }
    }

    /// Tell the agent if the hub's tool list is not the one it has.
    async fn compare(&self, tools: Option<String>) {
        let Some(tools) = tools else { return };
        let changed = {
            let mut listed = self.listed.lock().unwrap();
            let changed = listed.as_ref().is_some_and(|listed| *listed != tools);
            if changed {
                *listed = Some(tools);
            }
            changed
        };
        if changed {
            self.tools_changed().await;
        }
    }

    /// Ask the hub every few seconds until all its servers listed their tools.
    fn poll(self: &Arc<Self>) {
        if self.polling.swap(true, Ordering::AcqRel) {
            return;
        }
        let bridge = self.clone();
        tokio::spawn(async move {
            let since = Instant::now();
            while since.elapsed() < POLL_FOR {
                tokio::time::sleep(POLL_EVERY).await;
                let ping = r#"{"jsonrpc":"2.0","id":"mcp-hub-connect","method":"ping"}"#;
                let Ok(answer) = bridge.post(ping, &[]).await else {
                    continue;
                };
                bridge.compare(answer.tools).await;
                if answer.pending == 0 {
                    break;
                }
            }
            bridge.polling.store(false, Ordering::Release);
        });
    }
}

impl<W> Bridge<W> {
    /// Tell the hub that this session is over, so that it stops the session's copies of the
    /// `perAgent` servers now. Without this it notices within seconds that the process is gone.
    async fn end(&self, port: u16) {
        let url = format!("http://127.0.0.1:{port}{END_SESSION_PATH}");
        let mut request = self.http.post(url).header(SESSION_HEADER, &self.session);
        for (name, value) in self.headers.lock().unwrap().iter() {
            request = request.header(*name, value);
        }
        let sent = tokio::time::timeout(Duration::from_secs(2), request.send()).await;
        if let Ok(Err(e)) = sent {
            tracing::debug!("could not tell the hub the session ended: {e}");
        }
    }
}

/// Until the agent stops this process: SIGTERM or SIGHUP. Never elsewhere.
async fn stopped() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let (Ok(mut term), Ok(mut hangup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::hangup()),
        ) {
            tokio::select! {
                _ = term.recv() => {}
                _ = hangup.recv() => {}
            }
            return;
        }
    }
    std::future::pending::<()>().await
}

/// The data of the last event in a server-sent event stream: the answer to the request.
fn last_event(body: &[u8]) -> Option<Vec<u8>> {
    String::from_utf8_lossy(body)
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("data:"))
        .map(|data| data.trim().as_bytes().to_vec())
        .filter(|data| !data.is_empty())
}

/// Forward MCP messages read from `input`, one JSON object per line, to the hub on `port`
/// and write its answers to `output`, asking the hub to leave out the servers in `skip`.
/// Returns when `input` ends, or this process is told to stop: then the hub is told that
/// the session is over.
pub async fn run<R, W>(
    port: u16,
    store: SecretStore,
    skip: Vec<String>,
    input: R,
    output: W,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let bridge = Arc::new(Bridge {
        url: format!("http://127.0.0.1:{port}/mcp"),
        session: session_id(),
        folder: working_folder(),
        // No proxy for loopback, whatever the environment says, and no kept connections:
        // a new one costs nothing here, and a kept one can stall on a delayed ACK.
        http: reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .build()?,
        headers: Mutex::new(headers(&store, &skip).await?),
        store,
        skip,
        protocol: Mutex::new(None),
        agent: Mutex::new(None),
        output: tokio::sync::Mutex::new(output),
        running: Mutex::new(HashMap::new()),
        listed: Mutex::new(None),
        polling: AtomicBool::new(false),
        initialized: AtomicBool::new(false),
        subscriptions: Mutex::new(Vec::new()),
    });
    let mut lines = BufReader::new(input).lines();
    let stop = stopped();
    tokio::pin!(stop);
    loop {
        let line = tokio::select! {
            line = lines.next_line() => line,
            _ = &mut stop => break,
        };
        let Some(line) = line? else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            bail!("not a JSON-RPC message on stdin");
        };
        let Some(method) = message["method"].as_str() else {
            continue; // an answer: the hub never asks the agent anything
        };
        let id = message.get("id").filter(|id| !id.is_null()).cloned();
        if method == "notifications/cancelled" {
            // The hub keeps no session, so it cannot be told. Dropping the request closes
            // its connection, which the hub takes as the cancellation.
            let cancelled = &message["params"]["requestId"];
            let key = cancelled.to_string();
            if let Some(task) = bridge.running.lock().unwrap().remove(&key) {
                task.abort();
            }
            bridge
                .subscriptions
                .lock()
                .unwrap()
                .retain(|id| id != cancelled);
            continue;
        }
        if method == "subscriptions/listen"
            && let Some(id) = id
        {
            bridge.listen(id, &message).await;
            continue;
        }
        let method = method.to_owned();
        // The agent names itself when it opens the session, or from MCP 2026-07-28 on, in
        // every request.
        let info = match method.as_str() {
            "initialize" => Some(&message["params"]["clientInfo"]),
            _ => Some(&message["params"]["_meta"][META_CLIENT]).filter(|info| info.is_object()),
        };
        let unnamed = bridge.agent.lock().unwrap().is_none();
        if let Some(info) = info
            && (method == "initialize" || unnamed)
        {
            let name = info["name"].as_str().unwrap_or("unknown");
            let agent = format!("{name}/{}", info["version"].as_str().unwrap_or("?"));
            // Header values are printable ASCII.
            let agent = agent.chars().filter(|c| c.is_ascii_graphic()).take(80);
            *bridge.agent.lock().unwrap() = Some(agent.collect());
        }
        let extra = modern_headers(&message);
        let key = id.as_ref().map(Value::to_string);
        // Locked across the spawn, so the task cannot finish before it is listed.
        let mut running = bridge.running.lock().unwrap();
        let task = tokio::spawn({
            let (bridge, key) = (bridge.clone(), key.clone());
            async move {
                match id {
                    Some(id) => bridge.request(id, &method, line, extra).await,
                    None => drop(bridge.post(&line, &extra).await),
                }
                if let Some(key) = key {
                    bridge.running.lock().unwrap().remove(&key);
                }
            }
        });
        if let Some(key) = key {
            running.insert(key, task.abort_handle());
        }
    }
    for (_, task) in bridge.running.lock().unwrap().drain() {
        task.abort();
    }
    bridge.end(port).await;
    Ok(())
}
