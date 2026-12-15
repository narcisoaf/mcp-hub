//! One upstream MCP server, connected lazily and reconnected after failures.
//!
//! An HTTP upstream is reached over streamable HTTP. A command upstream is a child
//! process speaking MCP over stdin/stdout; "reconnecting" starts a new process.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};

use rmcp::{
    ClientHandler, ClientLifecycleMode, ClientServiceExt, Peer, RoleClient, ServiceError,
    model::{
        CallToolRequest, CallToolRequestParams, CallToolResponse, CallToolResult,
        CancelledNotificationParam, ClientCapabilities, ClientConfig, ClientRequest,
        Implementation, ProtocolVersion, RequestId, RequestMetaObject, SKILLS_EXTENSION_ID,
        ServerResult, Tool,
    },
    service::{ClientInitializeError, NotificationContext, PeerRequestOptions, RunningService},
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        auth::{AuthClient, AuthorizationManager},
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::ChildStderr;
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;

use crate::config::{Auth, Endpoint, ServerConfig, StdioCommand};
use crate::hub::hub_tools;
use crate::oauth::{KeyringCredentialStore, OAuthState, secret_env_key};
use crate::secrets::SecretStore;
use crate::stats::Stats;
use rmcp::transport::auth::CredentialStore;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const LIST_TIMEOUT: Duration = Duration::from_secs(60);
/// How many of a command server's last stderr lines to keep for a failed connect's error.
const STDERR_TAIL: usize = 20;
/// The longest an upstream that keeps failing is left alone between attempts.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(300);
/// How long [`Upstream::close`] waits for a connection to close before what is left of it is
/// killed. rmcp's own way can take several seconds: a command server gets 3 to exit once its
/// stdin is closed and 3 more after SIGTERM, an HTTP session 5 to be deleted.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// The hub as an upstream's MCP client: it only listens for the tools changing.
struct Handler {
    upstream: Weak<Upstream>,
}

impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        client_info()
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        if let Some(upstream) = self.upstream.upgrade() {
            tracing::debug!("[{}] tools changed", upstream.name());
            upstream.refresh_again.store(true, Ordering::Release);
            upstream.refresh();
        }
    }
}

type Client = RunningService<RoleClient, Handler>;

/// A live connection to the upstream; for a command server, dropping it kills the process.
struct Conn {
    /// Tells this connection from the ones before and after it.
    id: u64,
    service: Client,
    /// A command server's process. It leads its own process group, which holds all it started.
    pid: Option<u32>,
    since: Instant,
}

impl Conn {
    /// Close the connection. A command server is asked to exit (its stdin is closed, then
    /// SIGTERM, then SIGKILL, a few seconds apart), and then whatever is left of its process
    /// group is killed: a server that exits at once may leave behind what it started.
    async fn close(self) {
        self.close_within(None).await
    }

    /// [`Conn::close`], but kill what is left after `limit`.
    async fn close_within(self, limit: Option<Duration>) {
        let closing = self.service.cancel();
        match limit {
            // A close cut short goes on in the background; the kill below ends it.
            Some(limit) => drop(tokio::time::timeout(limit, closing).await),
            None => drop(closing.await),
        }
        if let Some(pid) = self.pid.filter(|pid| *pid > 1) {
            // SAFETY: this only sends a signal. The group is the server's own, never the
            // hub's: the server was started as the leader of a new one.
            unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
        }
    }
}

/// A connection lent to one request. While it exists the upstream counts as busy, so the
/// connection is not closed for being idle.
struct Lease<'a> {
    upstream: &'a Upstream,
    peer: Peer<RoleClient>,
    id: u64,
    /// The connection was made for this request.
    fresh: bool,
    /// A tool call: the idle time starts again when it ends.
    in_use: bool,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if self.in_use {
            *self.upstream.last_used.lock().unwrap() = Instant::now();
        }
        self.upstream.busy.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UpstreamError {
    /// Credentials are missing or expired: the user has to run a command.
    #[error("{0}")]
    NeedsLogin(String),
    /// A JSON-RPC error from the upstream, passed through to the agent unchanged.
    #[error("{0}")]
    Mcp(rmcp::ErrorData),
    #[error("{0}")]
    Other(String),
}

/// Why connecting failed, in words. rmcp's own message names its transport's types and leaves
/// out the cause underneath, such as "connection refused".
fn explain(e: &ClientInitializeError) -> String {
    use rmcp::transport::streamable_http_client::StreamableHttpError;
    let ClientInitializeError::TransportError { error, .. } = e else {
        return e.to_string();
    };
    let error: &(dyn std::error::Error + 'static) = &*error.error;
    match error.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
        Some(StreamableHttpError::Client(e)) => explain_http(e),
        _ => with_causes(error),
    }
}

fn explain_http(e: &reqwest::Error) -> String {
    let at = e.url().map_or_else(String::new, |url| {
        let host = url.host_str().unwrap_or("?");
        match url.port_or_known_default() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        }
    });
    let mut causes = std::iter::successors(std::error::Error::source(e), |e| e.source());
    let refused = causes.any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::ConnectionRefused)
    });
    if refused {
        format!(
            "nothing listens on {at} (connection refused): is the program that serves it running?"
        )
    } else if e.is_timeout() {
        format!("{at} did not answer in time")
    } else if e.is_connect() {
        let cause = std::iter::successors(std::error::Error::source(e), |e| e.source()).last();
        match cause {
            Some(cause) => format!("cannot connect to {at}: {cause}"),
            None => format!("cannot connect to {at}"),
        }
    } else {
        with_causes(e)
    }
}

/// An error and what caused it, as "error: cause: its cause".
fn with_causes(e: &(dyn std::error::Error + 'static)) -> String {
    let mut text = e.to_string();
    for cause in std::iter::successors(e.source(), |e| e.source()) {
        let cause = cause.to_string();
        if !text.contains(&cause) {
            text = format!("{text}: {cause}");
        }
    }
    text
}

/// The HTTP client for an upstream at `url`. There are two, shared by all upstreams.
///
/// Remote (https) servers get one that keeps connections open and speaks HTTP/2: requests to
/// a server then share a connection instead of each doing a TLS handshake. Local (http)
/// servers get one that does not keep connections, as in rmcp's own default: a new loopback
/// connection costs nothing, and reusing one can stall a request for 40 ms (delayed ACK).
fn http_client(url: &str) -> reqwest::Client {
    fn build(keep_connections: bool) -> reqwest::Client {
        // As rmcp's default client: only follow redirects that keep the request as it is
        // (307, 308) and stay on the same origin, so credentials never go elsewhere.
        let redirects = reqwest::redirect::Policy::custom(|attempt| {
            let keeps_request = matches!(attempt.status().as_u16(), 307 | 308);
            let same_origin = attempt
                .previous()
                .first()
                .is_some_and(|first| first.origin() == attempt.url().origin());
            if !keeps_request || !same_origin {
                attempt.stop()
            } else if attempt.previous().len() > 10 {
                attempt.error("too many redirects")
            } else {
                attempt.follow()
            }
        });
        let mut builder = reqwest::Client::builder().redirect(redirects);
        if !keep_connections {
            builder = builder.pool_max_idle_per_host(0);
        }
        builder.build().expect("HTTP client")
    }
    static REMOTE: LazyLock<reqwest::Client> = LazyLock::new(|| build(true));
    static LOCAL: LazyLock<reqwest::Client> = LazyLock::new(|| build(false));
    if url.starts_with("https:") {
        REMOTE.clone()
    } else {
        LOCAL.clone()
    }
}

/// How to open a connection: the old way only, or MCP 2026-07-28 if the server speaks it.
fn lifecycle(legacy: bool) -> ClientLifecycleMode {
    if legacy {
        ClientLifecycleMode::Initialize
    } else {
        ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: None,
        }
    }
}

/// What the hub says of itself to a server. Connecting the old way, it offers 2026-07-28 all
/// the same, as rmcp does: a server that takes it (a relay that needs its project first, say) then speaks it
/// in every request, and one that does not answers with a version of its own.
pub fn client_info() -> ClientConfig {
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("mcp-hub", env!("CARGO_PKG_VERSION")),
    )
}

/// Timing knobs. Fixed in production; tests shorten them.
#[derive(Debug, Clone)]
pub struct Timings {
    /// A cached tool list is served as it is for this long, then refreshed in the background.
    pub list_ttl: Duration,
    /// How long a tools/list waits for an upstream whose tools are not cached yet.
    pub cold_list_wait: Duration,
    /// How long an upstream is left alone after it failed once; doubles with every failure in
    /// a row, up to 5 minutes.
    pub retry_delay: Duration,
    /// How long a tool call may take.
    pub call_timeout: Duration,
    /// How long a server has to answer a ping after one of its calls timed out.
    pub ping_timeout: Duration,
    /// How often the memory of a command server with `maxMemoryMb` is measured.
    pub memory_check: Duration,
    /// How often a `perAgent` server checks for copies to end: those of agents that are gone,
    /// and those that stopped by themselves or for being idle.
    pub agent_check: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            list_ttl: Duration::from_secs(300),
            cold_list_wait: Duration::from_secs(5),
            retry_delay: Duration::from_secs(5),
            call_timeout: Duration::from_secs(300),
            ping_timeout: Duration::from_secs(5),
            memory_check: Duration::from_secs(15),
            agent_check: Duration::from_secs(15),
        }
    }
}

/// An upstream's tools under their hub names, as last fetched.
struct CachedTools {
    tools: Arc<Vec<Tool>>,
    /// The descriptions the hub cut, in full: see [`crate::hub::Listed`].
    full: Arc<HashMap<String, Vec<(String, String)>>>,
    fetched: Instant,
    /// Read from the file an earlier run saved it to, and not fetched since.
    saved: bool,
    /// [`Upstream::tools_generation`] when this list was cached.
    generation: u64,
}

/// An upstream's tools as saved on disk, for a restarted hub to list them at once.
#[derive(Serialize, Deserialize)]
struct SavedTools {
    /// What the list depends on: when it changes, the saved list is not used.
    fingerprint: String,
    tools: Vec<Tool>,
    full: HashMap<String, Vec<(String, String)>>,
    /// See [`Upstream::serves_skills`].
    #[serde(default)]
    skills: bool,
    /// The server speaks only MCP from before 2026-07-28: see [`Upstream::connect`].
    #[serde(default)]
    legacy: bool,
}

/// An upstream that failed, and until when it is not tried again.
struct Failing {
    /// Failures in a row.
    count: u32,
    until: Instant,
    error: String,
}

pub struct Upstream {
    pub server: ServerConfig,
    store: SecretStore,
    timings: Timings,
    stats: Stats,
    /// For the background tasks, which must not keep a dropped upstream alive.
    me: Weak<Upstream>,
    conn: Mutex<Option<Conn>>,
    connections: AtomicU64,
    /// Requests in flight. Goes up only under the `conn` lock, where the idle check reads it.
    busy: AtomicUsize,
    /// When the last tool call ended, or the connection was made if that is later.
    last_used: std::sync::Mutex<Instant>,
    cache: std::sync::Mutex<Option<CachedTools>>,
    failing: std::sync::Mutex<Option<Failing>>,
    /// Set while a background refresh of `cache` runs, so that there is only one.
    refreshing: AtomicBool,
    /// Bumped when a background refresh ends, whatever its outcome.
    refreshed: watch::Sender<u64>,
    /// The tools changed while a refresh was running: it has to fetch them once more.
    refresh_again: AtomicBool,
    /// Goes up every time the cached list changes.
    generation: AtomicU64,
    /// The file the tool list is saved to, if it is.
    saved_in: std::sync::OnceLock<PathBuf>,
    /// For a `perAgent` server: the copy each agent session has, by session.
    copies: Option<std::sync::Mutex<HashMap<String, Arc<Upstream>>>>,
    /// Set while the task that ends copies runs, so that there is only one.
    sweeping: AtomicBool,
    /// For a copy: the server it is a copy of, which keeps the tool list for all of them.
    parent: Weak<Upstream>,
    /// For a copy: the agent session it is for.
    session: Option<String>,
    /// For a copy: calls that hold it, so that it is not ended between being found and used.
    holders: AtomicUsize,
    /// The server only speaks MCP from before 2026-07-28: connect to it the old way at once,
    /// without asking first whether it speaks the new. For a copy, its server's says.
    legacy: AtomicBool,
    /// The MCP version the current or last connection speaks.
    protocol: std::sync::Mutex<Option<String>>,
    /// The server serves skills (the MCP Skills extension), as last connected to, or as an
    /// earlier run saved.
    skills: AtomicBool,
    /// For an `oauth` server: what its connections share about its credentials.
    oauth: Arc<OAuthState>,
    /// Set while the task that refreshes its OAuth tokens ahead of time runs.
    keeping_signed_in: AtomicBool,
}

/// A copy of a `perAgent` server lent to one call.
struct Held(Arc<Upstream>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.holders.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Whether the agent session `session` (as [`crate::connect`] makes them, "<pid>.<pid
/// namespace>.<random>") may still be there. Only a process in the hub's own pid namespace
/// can be checked; for any other the answer is yes, and its copy is ended by its idle time.
fn agent_alive(session: &str) -> bool {
    let mut parts = session.split('.');
    let (Some(pid), Some(ns)) = (parts.next(), parts.next()) else {
        return true;
    };
    let Ok(pid) = pid.parse::<libc::pid_t>() else {
        return true;
    };
    if pid <= 1 || ns != crate::connect::pid_namespace() {
        return true;
    }
    // SAFETY: signal 0 sends nothing; it only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Marks the background refresh as over, also if it panicked.
struct RefreshDone(Arc<Upstream>);

impl Drop for RefreshDone {
    fn drop(&mut self) {
        self.0.refreshing.store(false, Ordering::Release);
        self.0.refreshed.send_modify(|n| *n = n.wrapping_add(1));
    }
}

impl Upstream {
    pub fn new(server: ServerConfig, store: SecretStore) -> Arc<Self> {
        Self::with(server, store, Timings::default(), Stats::off())
    }

    pub fn with_timings(server: ServerConfig, store: SecretStore, timings: Timings) -> Arc<Self> {
        Self::with(server, store, timings, Stats::off())
    }

    /// An upstream that records in `stats` when it connects, stops and fails.
    pub fn with(
        server: ServerConfig,
        store: SecretStore,
        timings: Timings,
        stats: Stats,
    ) -> Arc<Self> {
        Self::build(server, store, timings, stats, None)
    }

    /// An upstream, or with `copy_of` a copy of that `perAgent` server for agent `session`.
    fn build(
        mut server: ServerConfig,
        store: SecretStore,
        timings: Timings,
        stats: Stats,
        copy_of: Option<(Weak<Upstream>, String)>,
    ) -> Arc<Self> {
        let copies = server.per_agent().filter(|_| copy_of.is_none());
        if copy_of.is_some()
            && let Endpoint::Stdio(stdio) = &mut server.endpoint
        {
            stdio.per_agent = None;
        }
        let (parent, session) = copy_of.unzip();
        Arc::new_cyclic(|me| Self {
            server,
            store,
            timings,
            stats,
            me: me.clone(),
            conn: Mutex::new(None),
            connections: AtomicU64::new(0),
            busy: AtomicUsize::new(0),
            last_used: std::sync::Mutex::new(Instant::now()),
            cache: std::sync::Mutex::new(None),
            failing: std::sync::Mutex::new(None),
            refreshing: AtomicBool::new(false),
            refreshed: watch::channel(0).0,
            refresh_again: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            saved_in: std::sync::OnceLock::new(),
            copies: copies.map(|_| std::sync::Mutex::new(HashMap::new())),
            sweeping: AtomicBool::new(false),
            parent: parent.unwrap_or_default(),
            session,
            holders: AtomicUsize::new(0),
            legacy: AtomicBool::new(false),
            protocol: std::sync::Mutex::new(None),
            skills: AtomicBool::new(false),
            oauth: Arc::default(),
            keeping_signed_in: AtomicBool::new(false),
        })
    }

    /// Save the tool list in `dir` whenever it changes, and start from the one an earlier run
    /// saved there: a restarted hub then lists every server's tools at once, without waiting
    /// for the slow ones. A saved list is fetched again when it is first asked for (for a
    /// server stopped for being idle, when it next starts).
    pub fn keep_tools_in(&self, dir: &Path) {
        let path = dir.join(format!("{}.json", self.name()));
        let saved = std::fs::read_to_string(&path).ok();
        let saved = saved.and_then(|text| serde_json::from_str::<SavedTools>(&text).ok());
        if let Some(saved) = saved.filter(|saved| saved.fingerprint == self.fingerprint()) {
            self.skills.store(saved.skills, Ordering::Release);
            self.legacy.store(saved.legacy, Ordering::Release);
            let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
            *self.cache.lock().unwrap() = Some(CachedTools {
                tools: Arc::new(saved.tools),
                full: Arc::new(saved.full),
                fetched: Instant::now(),
                saved: true,
                generation,
            });
        }
        let _ = self.saved_in.set(path);
    }

    /// What the tools the hub lists for this server depend on, apart from the server itself.
    fn fingerprint(&self) -> String {
        let s = &self.server;
        let about = format!(
            "{} {:?} {:?} {:?} {:?} {:?} {} {} {:?}",
            env!("CARGO_PKG_VERSION"),
            s.endpoint,
            s.auth,
            s.max_description,
            s.tools,
            s.fixed_args,
            s.read_only,
            s.compact_schemas,
            // Some servers serve other tools by header (GitHub's X-MCP-Toolsets).
            s.headers
        );
        let digest = <sha2::Sha256 as sha2::Digest>::digest(about.as_bytes());
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn save_tools(&self, cached: &CachedTools) {
        let Some(path) = self.saved_in.get() else {
            return;
        };
        let saved = SavedTools {
            fingerprint: self.fingerprint(),
            tools: cached.tools.to_vec(),
            full: (*cached.full).clone(),
            skills: self.skills.load(Ordering::Acquire),
            legacy: self.legacy.load(Ordering::Acquire),
        };
        let write = || -> std::io::Result<()> {
            crate::stats::private_dir(path.parent().unwrap_or(Path::new(".")))?;
            let temporary = path.with_extension("json.new");
            std::fs::write(&temporary, serde_json::to_vec(&saved)?)?;
            std::fs::rename(&temporary, path)
        };
        if let Err(e) = write() {
            tracing::debug!("[{}] cannot save the tool list: {e}", self.name());
        }
    }

    /// Save the tool list as it is, if it is saved at all.
    fn save_current(&self) {
        let cache = self.cache.lock().unwrap();
        if let Some(cached) = cache.as_ref() {
            self.save_tools(cached);
        }
    }

    /// Whether the hub passes on skills of this server (the MCP Skills extension): files of
    /// instructions an agent loads when a task calls for them. Only if the config asks for
    /// them, and not a `perAgent` server's: its copies are for tool calls.
    pub fn serves_skills(&self) -> bool {
        self.server.skills && self.copies.is_none() && self.skills.load(Ordering::Acquire)
    }

    /// Send the server one request other than a tool call (one for its skills, say), which may
    /// be sent again on a new connection if the old one has gone stale.
    pub async fn ask<T, F, Fut>(&self, what: &str, send: F) -> Result<T, UpstreamError>
    where
        F: Fn(Peer<RoleClient>) -> Fut,
        Fut: Future<Output = Result<T, ServiceError>>,
    {
        for attempt in 0..2 {
            let lease = self.lease(false).await?;
            let answer = tokio::time::timeout(LIST_TIMEOUT, send(lease.peer.clone())).await;
            return match answer {
                Ok(Ok(answer)) => Ok(answer),
                Ok(Err(ServiceError::McpError(e))) => Err(UpstreamError::Mcp(e)),
                Ok(Err(e)) => {
                    self.reset(lease.id, "error").await;
                    if !lease.fresh && attempt == 0 {
                        continue;
                    }
                    Err(self.convert(e))
                }
                Err(_) => {
                    self.reset(lease.id, "error").await;
                    Err(UpstreamError::Other(format!("{what} timed out")))
                }
            };
        }
        unreachable!()
    }

    /// Goes up every time the tools this server has change, also when they first arrive.
    pub fn tools_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// The server's tools are not known yet, and no attempt to fetch them has ended.
    pub fn pending(&self) -> bool {
        self.cache.lock().unwrap().is_none() && *self.refreshed.borrow() == 0
    }

    pub fn name(&self) -> &str {
        &self.server.name
    }

    fn handler(&self) -> Handler {
        Handler {
            upstream: self.me.clone(),
        }
    }

    /// Connect; for a command server, start it and say which process it is.
    ///
    /// MCP 2026-07-28 first: the server is asked which versions it speaks (`server/discover`),
    /// and one that answers with an error, or not within 10 seconds, is connected to the old
    /// way (`initialize`). A server found to speak only the old is connected to the old way
    /// from then on, also after a restart, until that fails. A server may still take 2026-07-28
    /// in `initialize`: see [`client_info`].
    async fn connect(&self) -> Result<(Client, Option<u32>), UpstreamError> {
        let owner = self.parent.upgrade();
        let owner = owner.as_deref().unwrap_or(self);
        let legacy = owner.legacy.load(Ordering::Acquire);
        let connected = self.connect_as(lifecycle(legacy)).await;
        if legacy && matches!(connected, Err(UpstreamError::Other(_))) {
            // Maybe it speaks the new by now: it is asked again next time.
            owner.legacy.store(false, Ordering::Release);
        }
        if let Ok((client, _)) = &connected {
            let version = client
                .peer()
                .peer_info()
                .map(|i| i.protocol_version.clone());
            let old = version.as_ref().is_none_or(ProtocolVersion::has_initialize);
            if old && !legacy {
                tracing::debug!("[{}] speaks MCP from before 2026-07-28", self.name());
            }
            if let Some(info) = client.peer().peer_info() {
                let capabilities = serde_json::to_string(&info.capabilities).unwrap_or_default();
                tracing::debug!("[{}] capabilities: {capabilities}", self.name());
                let extensions = info.capabilities.extensions.as_ref();
                let skills = extensions.is_some_and(|e| e.contains_key(SKILLS_EXTENSION_ID));
                let changed = owner.skills.swap(skills, Ordering::AcqRel) != skills;
                // Connected the old way, it stays so, whatever version it then took.
                let legacy = legacy || old;
                // For a restarted hub to know at once.
                if owner.legacy.swap(legacy, Ordering::AcqRel) != legacy || changed {
                    owner.save_current();
                }
            }
            *self.protocol.lock().unwrap() = version.map(|v| v.to_string());
        }
        connected
    }

    async fn connect_as(
        &self,
        lifecycle: ClientLifecycleMode,
    ) -> Result<(Client, Option<u32>), UpstreamError> {
        match &self.server.endpoint {
            Endpoint::Http(url) => Ok((self.connect_http(url.as_str(), lifecycle).await?, None)),
            Endpoint::Stdio(stdio) => self.connect_stdio(stdio, lifecycle).await,
        }
    }

    /// The MCP version the server speaks, as last connected to.
    pub fn protocol(&self) -> Option<String> {
        self.protocol.lock().unwrap().clone()
    }

    fn connect_timed_out(&self) -> UpstreamError {
        let secs = CONNECT_TIMEOUT.as_secs();
        UpstreamError::Other(match &self.server.endpoint {
            Endpoint::Http(_) => format!("connection timed out after {secs}s"),
            // On macOS a server started by an updated mcp-hub may wait for the user to allow
            // it something (files in Documents, say): macOS asks on behalf of the hub.
            Endpoint::Stdio(_) if cfg!(target_os = "macos") => format!(
                "started, but did not answer within {secs}s (is macOS showing a dialog asking \
                 to allow mcp-hub access to something?)"
            ),
            Endpoint::Stdio(_) => format!("started, but did not answer within {secs}s"),
        })
    }

    /// "stopped" or "disconnected": what a closed connection means for this kind of server.
    fn gone(&self) -> &'static str {
        match self.server.endpoint {
            Endpoint::Stdio(_) => "stopped",
            Endpoint::Http(_) => "disconnected",
        }
    }

    async fn connect_stdio(
        &self,
        stdio: &StdioCommand,
        lifecycle: ClientLifecycleMode,
    ) -> Result<(Client, Option<u32>), UpstreamError> {
        let name = &self.server.name;
        let mut cmd = tokio::process::Command::new(&stdio.command);
        cmd.args(&stdio.args);
        for (var, value) in &stdio.env {
            let value = crate::expand::expand(value)
                .map_err(|e| UpstreamError::Other(format!("env.{var}: {e}")))?;
            cmd.env(var, value);
        }
        if let Some(dir) = &stdio.cwd {
            // Checked here, as a missing cwd would otherwise be reported as a missing command.
            if !dir.is_dir() {
                return Err(UpstreamError::Other(format!(
                    "cwd {} is not a directory",
                    dir.display()
                )));
            }
            cmd.current_dir(dir);
        }
        for var in &stdio.secret_env {
            let value = self
                .store
                .get(&secret_env_key(name, var))
                .await
                .map_err(|e| UpstreamError::Other(format!("{e:#}")))?;
            let Some(value) = value else {
                return Err(UpstreamError::NeedsLogin(format!(
                    "{var} is not set, run \"mcp-hub set-token {name} {var}\""
                )));
            };
            cmd.env(var, value);
        }
        for (var, path) in &stdio.env_files {
            let value = crate::secrets::read_secret_file(path)
                .map_err(|e| UpstreamError::Other(format!("envFiles.{var}: {e:#}")))?;
            cmd.env(var, value);
        }
        // Its own process group, so that killing it also stops anything it started (npx, uvx).
        let mut cmd = process_wrap::tokio::CommandWrap::from(cmd);
        cmd.wrap(process_wrap::tokio::ProcessGroup::leader());
        let (transport, stderr) = TokioChildProcess::builder(cmd)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                let hint =
                    if e.kind() == std::io::ErrorKind::NotFound && !stdio.command.contains('/') {
                        " (not in PATH: use an absolute path, or set PATH in the server's env)"
                    } else {
                        ""
                    };
                UpstreamError::Other(format!("cannot start {}: {e}{hint}", stdio.command))
            })?;
        let pid = transport.id();
        let stderr = stderr.map(|s| tokio::spawn(log_stderr(name.clone(), s)));
        match self
            .handler()
            .serve_with_lifecycle(transport, lifecycle)
            .await
        {
            Ok(client) => Ok((client, pid)),
            Err(e) => {
                // The failed handshake dropped the transport, which kills the process; what it
                // printed last usually says why it did not start.
                let mut message = explain(&e);
                if let Some(task) = stderr
                    && let Ok(Ok(tail)) = tokio::time::timeout(Duration::from_secs(2), task).await
                    && !tail.is_empty()
                {
                    message = format!("{message}; stderr: {}", stderr_summary(tail));
                }
                Err(UpstreamError::Other(message))
            }
        }
    }

    async fn connect_http(
        &self,
        url: &str,
        lifecycle: ClientLifecycleMode,
    ) -> Result<Client, UpstreamError> {
        let name = &self.server.name;
        let other = |e: &dyn std::fmt::Display| UpstreamError::Other(e.to_string());
        let mut headers = HashMap::new();
        for (header, value) in &self.server.headers {
            let value = crate::expand::expand(value)
                .map_err(|e| UpstreamError::Other(format!("headers.{header}: {e}")))?;
            let bad = |what: &str| UpstreamError::Other(format!("headers.{header}: {what}"));
            headers.insert(
                header.parse().map_err(|_| bad("not a header name"))?,
                value.parse().map_err(|_| bad("not a valid header value"))?,
            );
        }
        let config = StreamableHttpClientTransportConfig::with_uri(url).custom_headers(headers);
        let serving = match &self.server.auth {
            Auth::None => {
                let transport =
                    StreamableHttpClientTransport::with_client(http_client(url), config);
                self.handler()
                    .serve_with_lifecycle(transport, lifecycle)
                    .await
            }
            Auth::Bearer | Auth::BearerFile(_) => {
                let token = match &self.server.auth {
                    // Read fresh on every connect, so a new token is taken without a restart.
                    Auth::BearerFile(path) => Some(
                        crate::secrets::read_secret_file(path)
                            .map_err(|e| UpstreamError::Other(format!("bearerFile: {e:#}")))?,
                    ),
                    _ => self
                        .store
                        .get(&format!("{name}:bearer"))
                        .await
                        .map_err(|e| other(&e))?,
                };
                let Some(token) = token else {
                    return Err(UpstreamError::NeedsLogin(format!(
                        "no token stored, run \"mcp-hub set-token {name}\""
                    )));
                };
                let transport = StreamableHttpClientTransport::with_client(
                    http_client(url),
                    config.auth_header(token),
                );
                self.handler()
                    .serve_with_lifecycle(transport, lifecycle)
                    .await
            }
            Auth::OAuth { .. } => {
                let mut refreshed = false;
                loop {
                    // Read the keyring fresh on every connect: `mcp-hub login` may have run
                    // meanwhile.
                    let mut manager = AuthorizationManager::new(url)
                        .await
                        .map_err(|e| other(&e))?;
                    manager.set_credential_store(self.credentials());
                    if !manager
                        .initialize_from_store()
                        .await
                        .map_err(|e| other(&e))?
                    {
                        return Err(UpstreamError::NeedsLogin(format!(
                            "not logged in, run \"mcp-hub login {name}\""
                        )));
                    }
                    let http = AuthClient::new(http_client(url), manager);
                    let transport =
                        StreamableHttpClientTransport::with_client(http, config.clone());
                    let serving = self
                        .handler()
                        .serve_with_lifecycle(transport, lifecycle.clone())
                        .await;
                    // Turned down: the tokens may have been revoked before they expired.
                    // Refresh them once and try again.
                    if let Err(e) = &serving
                        && e.is_authorization_required()
                        && !refreshed
                        && self.refresh_now(url).await.is_ok()
                    {
                        refreshed = true;
                        continue;
                    }
                    if serving.is_ok() {
                        self.keep_signed_in(url);
                    }
                    break serving;
                }
            }
        };
        serving.map_err(|e| {
            if e.is_authorization_required() {
                UpstreamError::NeedsLogin(self.sign_in_hint())
            } else {
                UpstreamError::Other(explain(&e))
            }
        })
    }

    /// Borrow the connection for one request, making it now if there is none. `in_use`
    /// says the request is a tool call, the only kind that keeps an idle upstream connected.
    async fn lease(&self, in_use: bool) -> Result<Lease<'_>, UpstreamError> {
        let mut slot = self.conn.lock().await;
        let lease = |conn: &Conn, fresh| {
            self.busy.fetch_add(1, Ordering::AcqRel);
            Lease {
                upstream: self,
                peer: conn.service.peer().clone(),
                id: conn.id,
                fresh,
                in_use,
            }
        };
        if let Some(conn) = slot.as_ref()
            && !conn.service.is_closed()
        {
            return Ok(lease(conn, false));
        }
        if let Some(conn) = slot.take() {
            tracing::info!("[{}] {} by itself", self.name(), self.gone());
            self.stopped(&conn, "exited");
            tokio::spawn(conn.close());
        }
        if let Some(e) = self.failing() {
            return Err(e);
        }
        let started = Instant::now();
        let connected = tokio::time::timeout(CONNECT_TIMEOUT, self.connect())
            .await
            .unwrap_or_else(|_| Err(self.connect_timed_out()));
        match connected {
            Ok((service, pid)) => {
                match pid {
                    Some(pid) if self.session.is_some() => {
                        tracing::info!("[{}] started for an agent, pid {pid}", self.name())
                    }
                    Some(pid) => tracing::info!("[{}] started, pid {pid}", self.name()),
                    None => tracing::debug!("[{}] connected", self.name()),
                }
                let ms = started.elapsed().as_millis() as u64;
                self.stats.record(
                    "connect",
                    serde_json::json!({
                        "server": self.name(),
                        "pid": pid,
                        "ms": ms,
                        "agent": self.session,
                        "protocol": self.protocol(),
                    }),
                );
                let id = self.connections.fetch_add(1, Ordering::Relaxed);
                let since = Instant::now();
                let conn = slot.insert(Conn {
                    id,
                    service,
                    pid,
                    since,
                });
                *self.last_used.lock().unwrap() = since;
                if let Some(idle) = self.server.idle_timeout {
                    tokio::spawn(close_when_idle(self.me.clone(), id, idle));
                }
                if let Endpoint::Stdio(stdio) = &self.server.endpoint
                    && let (Some(pid), Some(limit)) = (pid, stdio.max_memory_mb)
                {
                    tokio::spawn(stop_when_too_large(self.me.clone(), id, pid, limit));
                }
                Ok(lease(conn, true))
            }
            Err(e) => {
                self.failed(&e);
                Err(e)
            }
        }
    }

    /// Give up connection `id`, if it is still the current one, so the next request
    /// reconnects. It is closed in the background: that can take a few seconds. `why` is
    /// for the record.
    async fn reset(&self, id: u64, why: &str) {
        let mut slot = self.conn.lock().await;
        if slot.as_ref().is_some_and(|conn| conn.id == id)
            && let Some(conn) = slot.take()
        {
            self.stopped(&conn, why);
            tokio::spawn(conn.close());
        }
    }

    /// Record that `conn` is being closed, and why.
    fn stopped(&self, conn: &Conn, why: &str) {
        self.stats.record(
            "stop",
            serde_json::json!({
                "server": self.name(),
                "why": why,
                "upSeconds": conn.since.elapsed().as_secs(),
                "agent": self.session,
            }),
        );
    }

    /// Whether the upstream is connected right now (a command server: running). Not when it is
    /// being connected to, or the connection is otherwise busy being changed.
    pub fn is_connected(&self) -> bool {
        self.connected()
    }

    /// How many tools the hub lists for this server, if it knows.
    pub fn tool_count(&self) -> Option<usize> {
        self.cache
            .lock()
            .unwrap()
            .as_ref()
            .map(|cached| cached.tools.len())
    }

    /// Why the server failed, while it counts as failing: from its last failure until it next
    /// lists its tools or answers a call.
    pub fn failure(&self) -> Option<String> {
        let failing = self.failing.lock().unwrap();
        failing.as_ref().map(|f| f.error.clone())
    }

    /// Whether the upstream is connected right now (a command server: running).
    fn connected(&self) -> bool {
        self.conn
            .try_lock()
            .is_ok_and(|slot| slot.as_ref().is_some_and(|c| !c.service.is_closed()))
    }

    fn convert(&self, err: ServiceError) -> UpstreamError {
        match err {
            ServiceError::McpError(e) => UpstreamError::Mcp(e),
            e if e.is_authorization_required() => UpstreamError::NeedsLogin(self.sign_in_hint()),
            e => UpstreamError::Other(e.to_string()),
        }
    }

    /// What to do when the server turns the hub's credentials down.
    fn sign_in_hint(&self) -> String {
        let name = self.name();
        match &self.server.auth {
            Auth::OAuth { .. } => format!(
                "{name} wants the hub to sign in again: the owner can run \"mcp-hub login {name}\""
            ),
            Auth::Bearer => format!(
                "{name} turned its token down: the owner can store a new one with \"mcp-hub set-token {name}\""
            ),
            Auth::BearerFile(path) => format!(
                "{name} turned down the token in {}: the owner can put a new one there",
                path.display()
            ),
            Auth::None => format!(
                "{name} asks for credentials, and the hub's config gives it none: the owner can \
                 add \"oauth\": {{}} (or \"bearer\": true) to it, then sign in with \"mcp-hub login {name}\""
            ),
        }
    }

    fn credentials(&self) -> KeyringCredentialStore {
        KeyringCredentialStore::with_state(self.store.clone(), self.name(), self.oauth.clone())
    }

    /// Refresh the OAuth tokens now, whether or not they are about to expire: the server
    /// may have revoked them early.
    async fn refresh_now(&self, url: &str) -> Result<(), rmcp::transport::AuthError> {
        let mut manager = AuthorizationManager::new(url).await?;
        manager.set_credential_store(self.credentials());
        if !manager.initialize_from_store().await? {
            return Err(rmcp::transport::AuthError::AuthorizationRequired);
        }
        manager.refresh_token().await.map(drop)
    }

    /// Once connected with OAuth: refresh its tokens in the background before they expire,
    /// so that a server left alone for a while (or whose refresh tokens go stale unused)
    /// still lets the hub in. Stops when there is nothing to refresh, or the server turned
    /// the refresh token down.
    fn keep_signed_in(&self, url: &str) {
        if self.keeping_signed_in.swap(true, Ordering::AcqRel) {
            return;
        }
        let (me, url) = (self.me.clone(), url.to_owned());
        let retry = self.timings.retry_delay.max(Duration::from_secs(60));
        tokio::spawn(async move {
            let mut wait_at_least = retry;
            loop {
                let Some(upstream) = me.upgrade() else { return };
                let credentials = upstream.credentials().load().await;
                let next = credentials.ok().flatten().and_then(|c| {
                    crate::oauth::refresh_in(&c, crate::oauth::now_secs(), wait_at_least)
                });
                let Some(next) = next else {
                    upstream.keeping_signed_in.store(false, Ordering::Release);
                    return;
                };
                drop(upstream);
                tokio::time::sleep(next).await;
                let Some(upstream) = me.upgrade() else { return };
                match upstream.refresh_now(&url).await {
                    Ok(()) => {
                        tracing::info!("[{}] refreshed its sign-in ahead of time", upstream.name());
                        wait_at_least = retry;
                    }
                    Err(
                        e @ (rmcp::transport::AuthError::AuthorizationRequired
                        | rmcp::transport::AuthError::TokenRefreshRejected(_)),
                    ) => {
                        tracing::warn!(
                            "[{}] cannot stay signed in ({e}): run \"mcp-hub login {}\"",
                            upstream.name(),
                            upstream.name()
                        );
                        upstream.keeping_signed_in.store(false, Ordering::Release);
                        return;
                    }
                    // Offline, or the server is down: try again in a while, with what is kept.
                    Err(e) => {
                        tracing::warn!("[{}] refreshing its sign-in failed: {e}", upstream.name());
                        wait_at_least = retry;
                    }
                }
            }
        });
    }

    /// Whether the hub has what it needs to sign in to the server: "signedIn", "signedOut"
    /// (nothing stored, or the server turned it down), or `None` for a server that takes
    /// no credentials.
    pub async fn sign_in(&self) -> Option<&'static str> {
        let state = |ok: bool| Some(if ok { "signedIn" } else { "signedOut" });
        let set = |key: String| async move { matches!(self.store.get(&key).await, Ok(Some(_))) };
        match &self.server.auth {
            Auth::OAuth { .. } => {
                let credentials = self.credentials().load().await.ok().flatten();
                let credentials = credentials.filter(|c| c.token_response.is_some());
                state(credentials.is_some_and(|c| !self.oauth.rejected(c.token_received_at)))
            }
            Auth::Bearer => state(set(format!("{}:bearer", self.name())).await),
            Auth::BearerFile(path) => state(crate::secrets::read_secret_file(path).is_ok()),
            Auth::None => match &self.server.endpoint {
                Endpoint::Stdio(stdio) if !stdio.secret_env.is_empty() => {
                    for var in &stdio.secret_env {
                        if !set(secret_env_key(self.name(), var)).await {
                            return state(false);
                        }
                    }
                    state(true)
                }
                _ => None,
            },
        }
    }

    /// Note a failure: the upstream is not tried again for a while, longer each time in a
    /// row, so that agents asking for it do not turn one failure into a stream of attempts.
    fn failed(&self, error: &UpstreamError) {
        let record = |retry: Duration| {
            let message: String = error.to_string().chars().take(160).collect();
            self.stats.record(
                "fail",
                serde_json::json!({
                    "server": self.name(),
                    "error": message,
                    "retrySeconds": retry.as_secs(),
                }),
            );
        };
        // A missing or expired login is fixed by a command, which must work at once.
        if matches!(error, UpstreamError::NeedsLogin(_)) {
            tracing::warn!("[{}] {error}", self.name());
            return record(Duration::ZERO);
        }
        let mut failing = self.failing.lock().unwrap();
        let count = failing.as_ref().map_or(0, |f| f.count) + 1;
        let delay = self.timings.retry_delay * 2u32.saturating_pow(count - 1);
        let delay = delay.min(MAX_RETRY_DELAY);
        tracing::warn!(
            "[{}] {error}; next attempt in {}s at the earliest",
            self.name(),
            delay.as_secs()
        );
        record(delay);
        *failing = Some(Failing {
            count,
            until: Instant::now() + delay,
            error: error.to_string(),
        });
    }

    fn succeeded(&self) {
        self.failing.lock().unwrap().take();
    }

    /// The last failure, while the upstream is being left alone because of it.
    fn failing(&self) -> Option<UpstreamError> {
        let failing = self.failing.lock().unwrap();
        let f = failing.as_ref()?;
        let left = f.until.checked_duration_since(Instant::now())?;
        Some(UpstreamError::Other(format!(
            "{}; next attempt in {}s",
            f.error,
            left.as_secs_f32().ceil()
        )))
    }

    /// Ask the upstream for its tools, under their own names. Also updates the cached list.
    pub async fn list_tools(&self) -> Result<Vec<Tool>, UpstreamError> {
        for attempt in 0..2 {
            let lease = self.lease(false).await?;
            let started = Instant::now();
            let listing = tokio::time::timeout(LIST_TIMEOUT, lease.peer.list_all_tools()).await;
            let error = match listing {
                Ok(Ok(tools)) => {
                    self.succeeded();
                    let listed = hub_tools(&self.server, &tools).map_err(UpstreamError::Other)?;
                    let size =
                        |tools: &[Tool]| serde_json::to_vec(tools).map_or(0, |json| json.len());
                    self.stats.record(
                        "tools",
                        serde_json::json!({
                            "server": self.name(),
                            "ms": started.elapsed().as_millis() as u64,
                            "tools": listed.tools.len(),
                            "bytes": size(&listed.tools),
                            "bytesBeforeCuts": (!listed.full.is_empty() || listed.compacted > 0)
                                .then(|| size(&tools)),
                            "toolsCut": (!listed.full.is_empty()).then_some(listed.full.len()),
                            "schemasCompacted": (listed.compacted > 0).then_some(listed.compacted),
                        }),
                    );
                    let cached = CachedTools {
                        tools: Arc::new(listed.tools),
                        full: Arc::new(listed.full),
                        fetched: Instant::now(),
                        saved: false,
                        generation: 0,
                    };
                    // A copy's list is its server's, which lists it for all copies.
                    let parent = self.parent.upgrade();
                    parent.as_deref().unwrap_or(self).cache_tools(cached);
                    if self.copies.is_some() {
                        // Started only to list its tools: tool calls go to the copies.
                        drop(lease);
                        self.reset_current("listed").await;
                    }
                    return Ok(tools);
                }
                Ok(Err(ServiceError::McpError(e))) => UpstreamError::Mcp(e),
                Ok(Err(e)) => {
                    self.reset(lease.id, "error").await;
                    // An old connection may just have gone stale (session expired, server
                    // restarted): listing is idempotent, so try once more on a new one.
                    if !lease.fresh && attempt == 0 {
                        continue;
                    }
                    self.convert(e)
                }
                Err(_) => {
                    self.reset(lease.id, "error").await;
                    UpstreamError::Other("tools/list timed out".into())
                }
            };
            self.failed(&error);
            return Err(error);
        }
        unreachable!()
    }

    /// Keep `cached` as the tool list, and save it if it changed.
    fn cache_tools(&self, mut cached: CachedTools) {
        let mut cache = self.cache.lock().unwrap();
        let changed = cache
            .as_ref()
            .is_none_or(|old| old.tools != cached.tools || old.full != cached.full);
        cached.generation = if changed {
            self.save_tools(&cached);
            self.generation.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            self.generation.load(Ordering::Acquire)
        };
        *cache = Some(cached);
    }

    /// Give up the current connection, whichever it is: see [`Upstream::reset`].
    async fn reset_current(&self, why: &str) {
        let mut slot = self.conn.lock().await;
        if let Some(conn) = slot.take() {
            self.stopped(&conn, why);
            tokio::spawn(conn.close());
        }
    }

    /// The tools under their hub names, for the hub's own tools/list, from the cache.
    ///
    /// An old list is still returned, and refreshed in the background for the next caller. Only
    /// with nothing cached does this wait for the upstream, and not for long: `None` means it
    /// did not answer in time (its tools appear once it has) or it failed.
    pub async fn tools(&self) -> Option<Arc<Vec<Tool>>> {
        self.tools_as_of().await.0
    }

    /// [`Upstream::tools`], and the [`Upstream::tools_generation`] of what it returns.
    pub async fn tools_as_of(&self) -> (Option<Arc<Vec<Tool>>>, u64) {
        let cached = |cache: &Option<CachedTools>| match cache {
            Some(c) => {
                let old = c.saved || c.fetched.elapsed() >= self.timings.list_ttl;
                (Some(c.tools.clone()), c.generation, old)
            }
            None => (None, self.tools_generation(), false),
        };
        let (found, generation, old) = cached(&self.cache.lock().unwrap());
        if let Some(tools) = found {
            // Not if that would start a process that was stopped for being idle: its list is
            // fetched again whenever it starts.
            // A `perAgent` server is not kept running: its copies refresh the list as they start.
            let kept = self.server.idle_timeout.is_none() && self.copies.is_none();
            if old && (kept || self.connected()) {
                self.refresh();
            }
            return (Some(tools), generation);
        }
        if self.failing().is_some() {
            return (None, generation);
        }
        let mut done = self.refreshed.subscribe();
        self.refresh();
        let _ = tokio::time::timeout(self.timings.cold_list_wait, done.changed()).await;
        let (tools, generation, _) = cached(&self.cache.lock().unwrap());
        (tools, generation)
    }

    /// Whether the cached list has descriptions the hub cut short.
    pub fn cuts_descriptions(&self) -> bool {
        let cache = self.cache.lock().unwrap();
        cache.as_ref().is_some_and(|c| !c.full.is_empty())
    }

    /// What was cut from the tool listed as `hub_name`: each description in full, the
    /// tool's own under "" and a parameter's under its name.
    pub fn full_descriptions(&self, hub_name: &str) -> Option<Vec<(String, String)>> {
        let cache = self.cache.lock().unwrap();
        cache.as_ref()?.full.get(hub_name).cloned()
    }

    /// Fetch the tool list in the background, unless that is already happening or the
    /// upstream just failed.
    fn refresh(&self) {
        let Some(me) = self.me.upgrade() else { return };
        if self.failing().is_some() || self.refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        tokio::spawn(async move {
            let done = RefreshDone(me.clone());
            loop {
                me.refresh_again.store(false, Ordering::Release);
                // A failure is logged where it is recorded.
                if me.list_tools().await.is_err() {
                    break;
                }
                if !me.refresh_again.load(Ordering::Acquire) {
                    break;
                }
            }
            drop(done);
            // A change that came between the last check and the end.
            if me.refresh_again.load(Ordering::Acquire) {
                me.refresh();
            }
        });
    }

    /// Forward a tools/call. Results pass through unchanged; never retried, as it may have side effects.
    pub async fn call_tool(
        &self,
        params: CallToolRequestParams,
        cancel: CancellationToken,
    ) -> Result<CallToolResponse, UpstreamError> {
        self.call_tool_for(params, Caller::default(), cancel).await
    }

    /// [`Upstream::call_tool`] for the agent `caller`: a `perAgent` server passes it to that
    /// agent session's copy, started now if it has none.
    pub async fn call_tool_for(
        &self,
        params: CallToolRequestParams,
        caller: Caller<'_>,
        cancel: CancellationToken,
    ) -> Result<CallToolResponse, UpstreamError> {
        if self.copies.is_none() {
            return self.call_own(params, caller.asks, cancel).await;
        }
        let session = caller.session;
        let Some(session) = session else {
            return Err(UpstreamError::Other(format!(
                "{} gives every agent session a copy of its own, and this agent did not say \
                 which session it is in: connect it with \"mcp-hub connect\"",
                self.name()
            )));
        };
        let copy = self.copy_for(session)?;
        copy.0.call_own(params, caller.asks, cancel).await
    }

    /// The copy of this `perAgent` server for `session`, made now if there is none.
    fn copy_for(&self, session: &str) -> Result<Held, UpstreamError> {
        let Some(copies) = &self.copies else {
            unreachable!("only a perAgent server has copies")
        };
        let max = self.server.per_agent().unwrap_or(1);
        let mut copies = copies.lock().unwrap();
        let held = |copy: &Arc<Upstream>| {
            copy.holders.fetch_add(1, Ordering::AcqRel);
            Held(copy.clone())
        };
        if let Some(copy) = copies.get(session) {
            return Ok(held(copy));
        }
        if copies.len() >= max {
            // Copies that stopped hold no process: they make room first.
            let stopped: Vec<_> = copies
                .iter()
                .filter(|(_, copy)| copy.ended())
                .map(|(session, _)| session.clone())
                .collect();
            for session in stopped {
                if let Some(copy) = copies.remove(&session) {
                    tokio::spawn(async move { copy.close_because("idle").await });
                }
            }
        }
        if copies.len() >= max {
            return Err(UpstreamError::Other(format!(
                "{} already runs for {} other agent sessions, as many as its maxCopies: \
                 try again once one of them is done with it",
                self.name(),
                copies.len()
            )));
        }
        let copy = Self::build(
            self.server.clone(),
            self.store.clone(),
            self.timings.clone(),
            self.stats.clone(),
            Some((self.me.clone(), session.to_owned())),
        );
        let lent = held(&copy);
        copies.insert(session.to_owned(), copy);
        drop(copies);
        self.sweep();
        Ok(lent)
    }

    /// Whether this copy can go: no call holds it and it has no process running. Not while
    /// it is starting one (the connection is locked then).
    fn ended(&self) -> bool {
        if self.holders.load(Ordering::Acquire) > 0 || self.busy.load(Ordering::Acquire) > 0 {
            return false;
        }
        self.conn
            .try_lock()
            .is_ok_and(|slot| slot.as_ref().is_none_or(|c| c.service.is_closed()))
    }

    /// End the copies of agents that are gone and those that stopped, every
    /// [`Timings::agent_check`] for as long as there are copies.
    fn sweep(&self) {
        if self.sweeping.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = self.me.clone();
        let every = self.timings.agent_check;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                let Some(upstream) = me.upgrade() else { return };
                let Some(copies) = &upstream.copies else {
                    return;
                };
                let mut ending = Vec::new();
                {
                    let mut copies = copies.lock().unwrap();
                    copies.retain(|session, copy| {
                        let why = if !agent_alive(session) {
                            "agent gone"
                        } else if copy.ended() {
                            "idle"
                        } else {
                            return true;
                        };
                        ending.push((copy.clone(), why));
                        false
                    });
                    if copies.is_empty() {
                        // Under the lock: a copy made after this starts the task again.
                        upstream.sweeping.store(false, Ordering::Release);
                    }
                }
                let done = upstream.sweeping.load(Ordering::Acquire);
                for (copy, why) in ending {
                    if why == "agent gone" {
                        tracing::info!("[{}] its agent is gone: stopping its copy", copy.name());
                    }
                    tokio::spawn(async move { copy.close_because(why).await });
                }
                if !done {
                    return;
                }
            }
        });
    }

    /// The agent in `session` is done: stop its copy of this server, if it has one.
    pub fn end_session(&self, session: &str) {
        let Some(copies) = &self.copies else { return };
        if let Some(copy) = copies.lock().unwrap().remove(session) {
            tokio::spawn(async move { copy.close_because("agent done").await });
        }
    }

    /// How many agent sessions have a copy of this server now.
    pub fn copies(&self) -> usize {
        self.copies
            .as_ref()
            .map_or(0, |copies| copies.lock().unwrap().len())
    }

    async fn call_own(
        &self,
        params: CallToolRequestParams,
        asks: Option<&ClientCapabilities>,
        cancel: CancellationToken,
    ) -> Result<CallToolResponse, UpstreamError> {
        let first = self.call_once(params.clone(), asks, cancel.clone()).await;
        // Turned down mid-session: the tokens may have been revoked before they expired.
        // The call was not made, so it is safe to make it again with refreshed ones.
        if let (Err(UpstreamError::NeedsLogin(_)), Auth::OAuth { .. }, Endpoint::Http(url)) =
            (&first, &self.server.auth, &self.server.endpoint)
            && self.refresh_now(url.as_str()).await.is_ok()
        {
            return self.call_once(params, asks, cancel).await;
        }
        first
    }

    async fn call_once(
        &self,
        params: CallToolRequestParams,
        asks: Option<&ClientCapabilities>,
        cancel: CancellationToken,
    ) -> Result<CallToolResponse, UpstreamError> {
        let lease = self.lease(true).await?;
        if lease.fresh {
            // The server just (re)started, maybe as another version: ask for its tools again.
            self.refresh();
        }
        let limit = self.server.timeout_for(&params.name);
        let limit = limit.unwrap_or(self.timings.call_timeout);
        let call = tokio::time::timeout(limit, send_call(&lease.peer, params, asks));
        tokio::select! {
            result = call => match result {
                Ok(Ok(response)) => {
                    self.succeeded();
                    Ok(response)
                }
                Ok(Err(e)) => {
                    if !matches!(e, ServiceError::McpError(_)) {
                        self.reset(lease.id, "error").await;
                    }
                    Err(self.convert(e))
                }
                Err(_) => {
                    self.check_alive(lease.peer.clone(), lease.id);
                    Err(UpstreamError::Other(format!(
                        "tools/call timed out after {}s",
                        limit.as_secs()
                    )))
                }
            },
            _ = cancel.cancelled() => Err(UpstreamError::Other("cancelled by the client".into())),
        }
    }

    /// After a call on connection `id` timed out. The call was cancelled, but a server that
    /// is stuck does not act on that: if it does not even answer a ping, drop the connection
    /// (for a command server: kill it), so that the next request gets a new one.
    fn check_alive(&self, peer: Peer<RoleClient>, id: u64) {
        let Some(me) = self.me.upgrade() else { return };
        tokio::spawn(async move {
            let ping = peer.send_request(ClientRequest::PingRequest(Default::default()));
            let answer = tokio::time::timeout(me.timings.ping_timeout, ping).await;
            // An error for an answer still shows that it is listening.
            if !matches!(answer, Ok(Ok(_) | Err(ServiceError::McpError(_)))) {
                tracing::warn!("[{}] {}: it no longer answers", me.name(), me.gone());
                me.reset(id, "unresponsive").await;
            }
        });
    }

    /// Disconnect; a command server is asked to exit, then killed if it does not. So are
    /// the copies of a `perAgent` server.
    pub async fn close(&self) {
        let copies = self.copies.as_ref().map(|copies| {
            let mut copies = copies.lock().unwrap();
            copies.drain().map(|(_, copy)| copy).collect::<Vec<_>>()
        });
        let copies = copies.unwrap_or_default();
        let closing = copies.iter().map(|copy| copy.close_because("shutdown"));
        futures::future::join(
            futures::future::join_all(closing),
            self.close_because("shutdown"),
        )
        .await;
    }

    async fn close_because(&self, why: &str) {
        let conn = self.conn.lock().await.take();
        if let Some(conn) = conn {
            self.stopped(&conn, why);
            conn.close_within(Some(CLOSE_TIMEOUT)).await;
        }
    }
}

impl Drop for Upstream {
    /// Whatever ends an upstream without closing it first, its server's processes do not
    /// outlive it.
    fn drop(&mut self) {
        if let Some(pid) = self.conn.get_mut().as_ref().and_then(|c| c.pid)
            && pid > 1
        {
            // SAFETY: as in `Conn::close_within`: the group is the server's own.
            unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
        }
    }
}

/// Who a tool call is for.
#[derive(Default, Clone, Copy)]
pub struct Caller<'a> {
    /// The agent session, for a `perAgent` server: see [`crate::hub::SESSION_HEADER`].
    pub session: Option<&'a str>,
    /// What the agent can ask its user, if it speaks MCP 2026-07-28: see [`send_call`].
    pub asks: Option<&'a ClientCapabilities>,
}

/// Send a tools/call. For an agent that speaks MCP 2026-07-28 and can do what `asks` says
/// (show the user a form, have its model answer, say its folders), and a server that speaks
/// that version too, the server is told so. It may then answer that it needs such input
/// first: the agent gets that answer as it is, and calls again with the input.
async fn send_call(
    peer: &Peer<RoleClient>,
    params: CallToolRequestParams,
    asks: Option<&ClientCapabilities>,
) -> Result<CallToolResponse, ServiceError> {
    let modern = (peer.peer_info()).is_some_and(|info| !info.protocol_version.has_initialize());
    let Some(asks) = asks.filter(|_| modern) else {
        return peer.call_tool_once(params).await;
    };
    let mut capabilities = ClientCapabilities::default();
    capabilities.elicitation = asks.elicitation.clone();
    capabilities.sampling = asks.sampling.clone();
    capabilities.roots = asks.roots.clone();
    let mut meta = RequestMetaObject::new();
    meta.set_client_capabilities(capabilities);
    let mut options = PeerRequestOptions::no_options();
    options.meta = Some(meta);
    let request = ClientRequest::CallToolRequest(CallToolRequest::new(params));
    let handle = peer.send_request_with_option(request, options).await?;
    let mut abandoned = Abandoned(Some((peer.clone(), handle.id.clone())));
    let result = handle.await_response().await;
    abandoned.0 = None;
    match result? {
        ServerResult::CallToolResult(result) => Ok(CallToolResponse::Complete(result)),
        ServerResult::InputRequiredResult(result) => Ok(CallToolResponse::InputRequired(result)),
        ServerResult::CreateTaskResult(result) => Ok(CallToolResponse::Task(result)),
        // A result with nothing in it, which rmcp may have taken for another kind.
        other => serde_json::to_value(other)
            .ok()
            .and_then(|value| serde_json::from_value::<CallToolResult>(value).ok())
            .map(CallToolResponse::Complete)
            .ok_or(ServiceError::UnexpectedResponse),
    }
}

/// Tells the server that a request was given up, when the call waiting for it is dropped.
struct Abandoned(Option<(Peer<RoleClient>, RequestId)>);

impl Drop for Abandoned {
    fn drop(&mut self) {
        let Some((peer, id)) = self.0.take() else {
            return;
        };
        tokio::spawn(async move {
            let reason = Some("cancelled by the client".to_owned());
            let _ = peer
                .notify_cancelled(CancelledNotificationParam::new(Some(id), reason))
                .await;
        });
    }
}

/// Close connection `id` of an upstream once it had no tool call for `idle`. Ends when that
/// connection is gone, whoever closed it.
async fn close_when_idle(upstream: Weak<Upstream>, id: u64, idle: Duration) {
    loop {
        let wait = {
            let Some(upstream) = upstream.upgrade() else {
                return;
            };
            if upstream.busy.load(Ordering::Acquire) > 0 {
                idle
            } else {
                idle.saturating_sub(upstream.last_used.lock().unwrap().elapsed())
            }
        };
        tokio::time::sleep(wait.max(Duration::from_millis(50))).await;
        let Some(upstream) = upstream.upgrade() else {
            return;
        };
        let mut slot = upstream.conn.lock().await;
        if !slot.as_ref().is_some_and(|conn| conn.id == id) {
            return;
        }
        let closed = slot.as_ref().is_some_and(|conn| conn.service.is_closed());
        let unused = upstream.busy.load(Ordering::Acquire) == 0
            && upstream.last_used.lock().unwrap().elapsed() >= idle;
        if closed || unused {
            let Some(conn) = slot.take() else { return };
            drop(slot);
            upstream.stopped(&conn, if closed { "exited" } else { "idle" });
            if closed {
                tracing::info!("[{}] {} by itself", upstream.name(), upstream.gone());
            } else {
                tracing::info!(
                    "[{}] {}: no tool call for {}s",
                    upstream.name(),
                    upstream.gone(),
                    idle.as_secs()
                );
            }
            conn.close().await;
            return;
        }
    }
}

/// Stop a command server (connection `id`, process group `pid`) once it uses more than
/// `limit_mb` of memory. Ends when that connection is gone, whoever closed it.
async fn stop_when_too_large(upstream: Weak<Upstream>, id: u64, pid: u32, limit_mb: u64) {
    let mut was_over = false;
    loop {
        let Some(every) = upstream.upgrade().map(|u| u.timings.memory_check) else {
            return;
        };
        tokio::time::sleep(every).await;
        let Some(upstream) = upstream.upgrade() else {
            return;
        };
        let current = (upstream.conn.lock().await.as_ref())
            .is_some_and(|conn| conn.id == id && !conn.service.is_closed());
        if !current {
            return;
        }
        let measured = tokio::time::timeout(Duration::from_secs(10), group_memory_mb(pid)).await;
        let used = match measured {
            Ok(Ok(mb)) => mb,
            Ok(Err(e)) => {
                tracing::warn!(
                    "[{}] maxMemoryMb is not enforced: cannot run ps: {e}",
                    upstream.name()
                );
                return;
            }
            Err(_) => continue,
        };
        // Twice in a row, so that a short peak is let through.
        if used > limit_mb && was_over {
            tracing::warn!(
                "[{}] stopped: it uses {used} MB, more than its maxMemoryMb of {limit_mb}",
                upstream.name()
            );
            upstream.reset(id, "memory").await;
            return;
        }
        was_over = used > limit_mb;
    }
}

/// Resident memory, in MB, of all the processes in process group `pgid`. Asked of `ps`,
/// which answers the same way on Linux and macOS.
async fn group_memory_mb(pgid: u32) -> std::io::Result<u64> {
    let output = tokio::process::Command::new("ps")
        .args(["-A", "-o", "pgid=", "-o", "rss="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await?;
    let kb: u64 = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let group: u32 = fields.next()?.parse().ok()?;
            let rss: u64 = fields.next()?.parse().ok()?;
            (group == pgid).then_some(rss)
        })
        .sum();
    Ok(kb / 1024)
}

/// The line that most likely says why a process died: the last one mentioning an error
/// (Node prints its stack after the message, Python before), else the last three.
fn stderr_summary(tail: VecDeque<String>) -> String {
    if let Some(line) = tail
        .iter()
        .rev()
        .find(|l| l.to_ascii_lowercase().contains("error"))
    {
        return line.trim().to_owned();
    }
    let skip = tail.len().saturating_sub(3);
    tail.into_iter().skip(skip).collect::<Vec<_>>().join(" | ")
}

/// Log a command server's stderr until it exits, then return its last lines.
async fn log_stderr(name: String, stderr: ChildStderr) -> VecDeque<String> {
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    let mut tail = VecDeque::with_capacity(STDERR_TAIL);
    // Byte lines, not `lines()`: invalid UTF-8 must not stop the draining, or the child blocks
    // once the pipe is full.
    while let Ok(n) = reader.read_until(b'\n', &mut buf).await
        && n > 0
    {
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end();
        if !line.is_empty() {
            tracing::info!(target: "mcp_hub::stderr", "{name}: {line}");
            if tail.len() == STDERR_TAIL {
                tail.pop_front();
            }
            tail.push_back(line.chars().take(500).collect());
        }
        buf.clear();
    }
    tail
}
