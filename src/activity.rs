//! The activity record: what the hub is doing now and what it did, as files another program
//! (a dashboard) reads, in a folder the config names (`"activity": {"dir": …}`). Off unless the
//! config asks for it.
//!
//! The folder holds two files, in a format shared with the other programs that write one
//! (`tests/fixtures/activity-examples.json`):
//!
//! - `now.json`: the hub's state (the calls in flight, each server's state and tool count, the
//!   servers that failed or stopped by themselves, agent sessions, calls in the last hour,
//!   memory), rewritten whole through a temporary file and a rename, so it is never read half
//!   written: at every change, at most every 2 seconds, and once a minute;
//! - `history.jsonl`: one line per finished tool call and per server connected, stopped or
//!   failed. Opened, appended to and closed for each line, so someone else may cut or rotate it
//!   at any time.
//!
//! Like the record for `mcp-hub stats`, it holds names, times, sizes, outcomes and the hub's own
//! error messages; never the arguments of a call, what it returned, or which session it came
//! from. Unlike that record, its files are readable by every local user (0644): the folder's
//! permissions say who may read it. The hub never creates the folder itself.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::upstream::Upstream;

/// The format's version, every file's `v`.
pub const VERSION: u64 = 1;
/// The writer's name in `now.json`.
pub const WRITER: &str = "mcp-hub";
/// The shortest time between two writes of `now.json`.
pub const MIN_INTERVAL: Duration = Duration::from_secs(2);
/// `now.json` is written at least this often, for memory and the calls of the last hour.
const REFRESH: Duration = Duration::from_secs(60);
/// An agent session counts as active this long after its last tool list or call.
const SESSION_IDLE: Duration = Duration::from_secs(30 * 60);
const HOUR: Duration = Duration::from_secs(3600);

/// `t` as the files write times: UTC, RFC 3339, to the second ("2026-12-11T14:02:07Z").
pub fn rfc3339(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// A call in flight.
struct Flight {
    server: String,
    tool: String,
    by: String,
    started: SystemTime,
}

/// A server stopped by itself, or failing: since when, and why.
struct Problem {
    since: SystemTime,
    text: String,
}

#[derive(Default)]
struct State {
    /// By id, in the order they started (ids grow).
    flights: BTreeMap<u64, Flight>,
    /// When each call of the last hour ended.
    ended: VecDeque<Instant>,
    /// Agent sessions by their tag, and when each was last seen.
    sessions: HashMap<String, Instant>,
    /// Servers whose connection ended by itself, until they connect again.
    stopped: BTreeMap<String, Problem>,
    /// Since when each failing server has been failing.
    failing: BTreeMap<String, SystemTime>,
    /// The last call that ended: its id, when, its outcome and a line about it.
    last: Option<Value>,
    /// The hub has stopped: `now.json` says so, and nothing more is written to it.
    off: bool,
}

#[derive(Default)]
struct Throttle {
    last: Option<Instant>,
    scheduled: bool,
}

struct Inner {
    dir: PathBuf,
    started: SystemTime,
    /// Ids are "<prefix>-<n>": the prefix is the hub's start time, so they differ across runs.
    prefix: String,
    seq: AtomicU64,
    state: Mutex<State>,
    throttle: Mutex<Throttle>,
    servers: Mutex<Vec<Weak<Upstream>>>,
    /// The last write failed: logged once, until one succeeds again.
    failing: AtomicBool,
    /// Held while `now.json` is written.
    writing: Mutex<()>,
}

/// The activity record being written. Cheap to clone; one that is off writes nothing.
#[derive(Clone, Default)]
pub struct Activity(Option<Arc<Inner>>);

impl Activity {
    pub fn off() -> Self {
        Self(None)
    }

    /// Write into `dir`, which must exist: the hub does not create it. Until it does, nothing
    /// is written (and that is logged once).
    pub fn open(dir: &Path) -> Self {
        let started = SystemTime::now();
        let secs = started
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Self(Some(Arc::new(Inner {
            dir: dir.to_owned(),
            started,
            prefix: format!("{secs:x}"),
            seq: AtomicU64::new(0),
            state: Mutex::default(),
            throttle: Mutex::default(),
            servers: Mutex::default(),
            failing: AtomicBool::new(false),
            writing: Mutex::default(),
        })))
    }

    pub fn is_on(&self) -> bool {
        self.0.is_some()
    }

    /// The servers whose state `now.json` shows. Also writes it at once, and then once a
    /// minute (in the background: call it inside the hub's runtime).
    pub fn watch(&self, upstreams: &[Arc<Upstream>]) {
        let Some(inner) = &self.0 else { return };
        *inner.servers.lock().unwrap() = upstreams.iter().map(Arc::downgrade).collect();
        inner.write_now();
        if tokio::runtime::Handle::try_current().is_ok() {
            let weak = Arc::downgrade(inner);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(REFRESH).await;
                    let Some(inner) = weak.upgrade() else { return };
                    if inner.state.lock().unwrap().off {
                        return;
                    }
                    inner.changed();
                }
            });
        }
    }

    /// A tool call starts: it is in `now.json` until the returned [`Call`] ends, or is dropped
    /// (the agent went away), which records it as cancelled. `client` is the agent's name as
    /// it gave it; `session` the tag of its session, which is counted and never written.
    pub fn call(
        &self,
        server: &str,
        tool: &str,
        client: Option<&str>,
        session: Option<&str>,
    ) -> Call {
        let Some(inner) = &self.0 else {
            return Call(None);
        };
        let id = inner.seq.fetch_add(1, Ordering::Relaxed);
        let flight = Flight {
            server: server.to_owned(),
            tool: tool.to_owned(),
            by: by(client),
            started: SystemTime::now(),
        };
        {
            let mut state = inner.state.lock().unwrap();
            state.flights.insert(id, flight);
            if let Some(session) = session {
                state.sessions.insert(session.to_owned(), Instant::now());
            }
        }
        inner.changed();
        Call(Some((
            inner.clone(),
            id,
            Instant::now(),
            client.map(str::to_owned),
        )))
    }

    /// An agent session listed the tools (it counts as active).
    pub fn seen(&self, session: Option<&str>) {
        let (Some(inner), Some(session)) = (&self.0, session) else {
            return;
        };
        let new = {
            let mut state = inner.state.lock().unwrap();
            state
                .sessions
                .insert(session.to_owned(), Instant::now())
                .is_none()
        };
        if new {
            inner.changed();
        }
    }

    /// An agent session said it is done.
    pub fn session_ended(&self, session: &str) {
        let Some(inner) = &self.0 else { return };
        if inner
            .state
            .lock()
            .unwrap()
            .sessions
            .remove(session)
            .is_some()
        {
            inner.changed();
        }
    }

    /// An event of [`crate::stats::Stats`]: a server connected, stopped, failed or listed its
    /// tools. The first three are lines of history, as `kind` "server".
    pub fn event(&self, event: &str, fields: &Value) {
        let Some(inner) = &self.0 else { return };
        if !matches!(event, "connect" | "stop" | "fail" | "tools") {
            return;
        }
        let server = fields["server"].as_str().unwrap_or("?").to_owned();
        // A copy of a `perAgent` server, for one agent: they come and go with the agents.
        let copy = !fields["agent"].is_null();
        if !copy {
            let mut state = inner.state.lock().unwrap();
            match event {
                "connect" => {
                    state.stopped.remove(&server);
                }
                "stop" => {
                    let why = fields["why"].as_str().unwrap_or("stopped");
                    if let Some(text) = stopped_by_itself(why) {
                        let since = SystemTime::now();
                        let text = text.to_owned();
                        state
                            .stopped
                            .insert(server.clone(), Problem { since, text });
                    }
                }
                _ => {}
            }
        }
        if event != "tools" {
            inner.server_line(event, &server, fields, copy);
        }
        inner.changed();
    }

    /// The hub is stopping: `now.json` says it is off, at once.
    pub fn stop(&self) {
        let Some(inner) = &self.0 else { return };
        inner.state.lock().unwrap().off = true;
        inner.write_now();
    }
}

/// A tool call in flight; see [`Activity::call`].
#[must_use]
pub struct Call(Option<(Arc<Inner>, u64, Instant, Option<String>)>);

impl Call {
    /// The call ended: `fields` are those of its event in the `mcp-hub stats` record
    /// (`outcome`, `error`, `ms`, `text`, `structured`, `cut`…). `cancelled`: the agent
    /// cancelled it.
    pub fn end(mut self, fields: &Value, cancelled: bool) {
        if let Some((inner, id, _, client)) = self.0.take() {
            inner.ended(id, fields, cancelled, client);
        }
    }
}

impl Drop for Call {
    /// Never ended: the agent went away while it ran, and the hub dropped it.
    fn drop(&mut self) {
        if let Some((inner, id, started, client)) = self.0.take() {
            let ms = started.elapsed().as_millis() as u64;
            let fields = json!({"ms": ms, "outcome": "cancelled"});
            inner.ended(id, &fields, true, client);
        }
    }
}

/// Who a call is by: "agent:<its name without the version>", as `mcp-hub stats` shows agents.
fn by(client: Option<&str>) -> String {
    let client = client.unwrap_or("unknown");
    let name = client.split(['/', ' ']).next().unwrap_or(client);
    format!("agent:{}", if name.is_empty() { "unknown" } else { name })
}

/// Why a server stopped, as a problem, if it stopped by itself or for something wrong; `None`
/// when the hub stopped it on purpose (idle, shutdown, agent done…).
fn stopped_by_itself(why: &str) -> Option<&'static str> {
    Some(match why {
        "exited" => "exited by itself",
        "error" => "connection dropped after an error",
        "unresponsive" => "stopped: did not answer",
        "memory" => "stopped: used too much memory",
        _ => return None,
    })
}

/// The hub's own memory, as it and its cgroup see it, in bytes: resident (`VmRSS`), and the
/// cgroup's `memory.current` and `memory.max` (`null` when unreadable or unlimited).
fn memory() -> Value {
    let rss = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            let line = s.lines().find(|l| l.starts_with("VmRSS:"))?;
            let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
            Some(kb * 1024)
        });
    let cgroup = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|s| {
            let path = s.lines().find_map(|l| l.strip_prefix("0::"))?;
            Some(PathBuf::from("/sys/fs/cgroup").join(path.trim_start_matches('/')))
        });
    let read = |name: &str| -> Option<u64> {
        let text = std::fs::read_to_string(cgroup.as_ref()?.join(name)).ok()?;
        text.trim().parse().ok()
    };
    json!({"rssBytes": rss, "cgroupBytes": read("memory.current"), "maxBytes": read("memory.max")})
}

impl Inner {
    fn id(&self, n: u64) -> String {
        format!("{}-{n}", self.prefix)
    }

    fn ended(self: &Arc<Self>, id: u64, fields: &Value, cancelled: bool, client: Option<String>) {
        let ended = SystemTime::now();
        let Some(flight) = self.state.lock().unwrap().flights.remove(&id) else {
            return;
        };
        let hub_outcome = fields["outcome"].as_str().unwrap_or("ok");
        let outcome = if cancelled || hub_outcome == "cancelled" {
            "cancelled"
        } else if matches!(hub_outcome, "ok" | "input_required") {
            "ok"
        } else {
            "error"
        };
        let error = match outcome {
            "ok" => None,
            _ => Some(
                fields["error"]
                    .as_str()
                    .unwrap_or(match outcome {
                        "cancelled" => "cancelled by the client",
                        _ => hub_outcome,
                    })
                    .to_owned(),
            ),
        };
        let mut extra = Map::new();
        extra.insert("server".into(), flight.server.clone().into());
        extra.insert("tool".into(), flight.tool.clone().into());
        if let Some(client) = client {
            extra.insert("client".into(), client.into());
        }
        extra.insert("hubOutcome".into(), hub_outcome.into());
        for key in [
            "ms",
            "text",
            "structured",
            "cut",
            "compacted",
            "folder",
            "answering",
        ] {
            if !fields[key].is_null() {
                extra.insert(key.into(), fields[key].clone());
            }
        }
        let started = rfc3339(flight.started);
        let ended_at = rfc3339(ended);
        let line = json!({
            "v": VERSION,
            "t": ended_at,
            "kind": "call",
            "id": self.id(id),
            "started": started,
            "ended": ended_at,
            "outcome": outcome,
            "by": flight.by,
            "counts": {},
            "error": error,
            "parent": null,
            "extra": extra,
        });
        self.append(&line);
        {
            let mut state = self.state.lock().unwrap();
            state.ended.push_back(Instant::now());
            let ms = fields["ms"].as_u64().unwrap_or(0);
            state.last = Some(json!({
                "id": self.id(id),
                "ended": ended_at,
                "outcome": outcome,
                "summary": format!("{}{}{}, {ms} ms", flight.server, crate::hub::SEP, flight.tool),
            }));
        }
        self.changed();
    }

    fn server_line(&self, event: &str, server: &str, fields: &Value, copy: bool) {
        let now = rfc3339(SystemTime::now());
        let (outcome, error) = match event {
            "connect" => ("ok", None),
            "stop" => ("stopped", None),
            _ => ("failed", fields["error"].as_str()),
        };
        let mut extra = Map::new();
        extra.insert("server".into(), server.into());
        extra.insert("event".into(), event.into());
        for key in ["why", "ms", "pid", "protocol", "upSeconds", "retrySeconds"] {
            if !fields[key].is_null() {
                extra.insert(key.into(), fields[key].clone());
            }
        }
        if copy {
            extra.insert("forAgent".into(), true.into());
        }
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let line = json!({
            "v": VERSION,
            "t": now,
            "kind": "server",
            "id": self.id(n),
            "started": null,
            "ended": now,
            "outcome": outcome,
            "by": "hub",
            "counts": {},
            "error": error,
            "parent": null,
            "extra": extra,
        });
        self.append(&line);
    }

    /// Add a line to `history.jsonl`: opened, written in one write, closed.
    fn append(&self, line: &Value) {
        let mut bytes = line.to_string().into_bytes();
        bytes.push(b'\n');
        let path = self.dir.join("history.jsonl");
        let written = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
            readable(&file)?;
            file.write_all(&bytes)
        })();
        self.result(written);
    }

    /// Something in `now.json` changed: write it now, or at most [`MIN_INTERVAL`] after the
    /// last write (the latest state then).
    fn changed(self: &Arc<Self>) {
        let wait = {
            let mut throttle = self.throttle.lock().unwrap();
            if throttle.scheduled {
                return;
            }
            let wait = throttle.last.map_or(Duration::ZERO, |last| {
                MIN_INTERVAL.saturating_sub(last.elapsed())
            });
            // Written by a task of its own, even at once: a change may come from code that
            // holds a lock `now.json` needs (a server failing records it under its own).
            if tokio::runtime::Handle::try_current().is_err() {
                throttle.last = Some(Instant::now());
                None
            } else {
                throttle.scheduled = true;
                Some(wait)
            }
        };
        match wait {
            None => self.write(),
            Some(wait) => {
                let weak = Arc::downgrade(self);
                tokio::spawn(async move {
                    tokio::time::sleep(wait).await;
                    if let Some(inner) = weak.upgrade() {
                        {
                            let mut throttle = inner.throttle.lock().unwrap();
                            throttle.scheduled = false;
                            throttle.last = Some(Instant::now());
                        }
                        inner.write();
                    }
                });
            }
        }
    }

    /// Write `now.json` at once, whatever the throttle says.
    fn write_now(&self) {
        self.throttle.lock().unwrap().last = Some(Instant::now());
        self.write();
    }

    fn write(&self) {
        let _one_at_a_time = self.writing.lock().unwrap();
        let mut text = serde_json::to_string_pretty(&self.now()).unwrap_or_default();
        text.push('\n');
        let written = (|| -> std::io::Result<()> {
            let path = self.dir.join("now.json");
            let temporary = self.dir.join(format!(".now.json.{}", std::process::id()));
            let mut file = std::fs::File::create(&temporary)?;
            let done = readable(&file)
                .and_then(|()| file.write_all(text.as_bytes()))
                .and_then(|()| std::fs::rename(&temporary, path));
            if done.is_err() {
                let _ = std::fs::remove_file(&temporary);
            }
            done
        })();
        self.result(written);
    }

    fn result(&self, written: std::io::Result<()>) {
        match written {
            Ok(()) => self.failing.store(false, Ordering::Relaxed),
            Err(e) => {
                if !self.failing.swap(true, Ordering::Relaxed) {
                    tracing::warn!("activity record: {}: {e}", self.dir.display());
                }
            }
        }
    }

    /// What `now.json` says right now.
    fn now(&self) -> Value {
        let upstreams: Vec<_> = {
            let servers = self.servers.lock().unwrap();
            servers.iter().filter_map(Weak::upgrade).collect()
        };
        // Asked before the state is locked: a server records its events while it holds its
        // own locks, and an event locks the state.
        let infos: Vec<_> = upstreams
            .iter()
            .map(|u| {
                let failure = u.failure();
                (
                    u.name(),
                    u.tool_count(),
                    failure,
                    u.is_connected(),
                    u.copies(),
                )
            })
            .collect();
        let mut state = self.state.lock().unwrap();
        let state = &mut *state;
        let now = SystemTime::now();
        while state.ended.front().is_some_and(|t| t.elapsed() > HOUR) {
            state.ended.pop_front();
        }
        state
            .sessions
            .retain(|_, seen| seen.elapsed() < SESSION_IDLE);

        let mut servers = Vec::new();
        let mut problems = Vec::new();
        let mut tools = 0;
        for (name, count, failure, connected, copies) in infos {
            tools += count.unwrap_or(0);
            let server_state = if let Some(error) = &failure {
                let since = *state.failing.entry(name.to_owned()).or_insert(now);
                problems.push(
                    json!({"key": format!("server:{name}"), "since": rfc3339(since),
                                     "text": error.chars().take(160).collect::<String>()}),
                );
                "failed"
            } else if connected {
                state.failing.remove(name);
                state.stopped.remove(name);
                "connected"
            } else if let Some(stopped) = state.stopped.get(name) {
                state.failing.remove(name);
                problems.push(json!({"key": format!("server:{name}"),
                                     "since": rfc3339(stopped.since), "text": stopped.text}));
                "disconnected"
            } else {
                state.failing.remove(name);
                "idle"
            };
            let mut server = json!({"name": name, "state": server_state, "tools": count});
            if copies > 0 {
                server["copies"] = copies.into();
            }
            servers.push(server);
        }

        let current: Vec<_> = state
            .flights
            .iter()
            .filter(|_| !state.off)
            .map(|(id, f)| {
                json!({
                    "id": self.id(*id),
                    "kind": "call",
                    "title": format!("{}{}{}", f.server, crate::hub::SEP, f.tool),
                    "started": rfc3339(f.started),
                    "by": f.by,
                })
            })
            .collect();
        let plural = |n: usize, one: &str| {
            if n == 1 {
                one.to_owned()
            } else {
                format!("{one}s")
            }
        };
        let detail = if state.off {
            "stopped".to_owned()
        } else {
            format!(
                "{} {}, {tools} {}",
                upstreams.len(),
                plural(upstreams.len(), "server"),
                plural(tools, "tool")
            )
        };
        let (run_state, controls) = if state.off {
            ("off", json!([]))
        } else {
            ("running", json!(["restart"]))
        };
        json!({
            "v": VERSION,
            "writer": WRITER,
            "updated": rfc3339(now),
            "state": run_state,
            "since": rfc3339(self.started),
            "detail": detail,
            "current": current,
            "queue": {"count": 0, "next": []},
            "last": state.last.clone(),
            "problems": if state.off { json!([]) } else { json!(problems) },
            "controls": controls,
            "extra": {
                "version": env!("CARGO_PKG_VERSION"),
                "pid": std::process::id(),
                "servers": servers,
                "tools": tools,
                "sessionsActive": state.sessions.len(),
                "callsInFlight": state.flights.len(),
                "callsLastHour": state.ended.len(),
                "memory": memory(),
            },
        })
    }
}

/// Make `file` readable by every local user (0644), whatever the hub's umask (its unit has 0077).
fn readable(file: &std::fs::File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o777 != 0o644 {
            file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let t = UNIX_EPOCH + Duration::from_secs(1_796_998_927);
        assert_eq!(rfc3339(t), "2026-12-11T14:22:07Z");
        let leap = UNIX_EPOCH + Duration::from_secs(951_782_400);
        assert_eq!(rfc3339(leap), "2000-02-29T00:00:00Z");
        let end = UNIX_EPOCH + Duration::from_secs(4_102_444_799);
        assert_eq!(rfc3339(end), "2099-12-31T23:59:59Z");
    }

    #[test]
    fn agents() {
        assert_eq!(by(Some("claude-code/2.1 (cli)")), "agent:claude-code");
        assert_eq!(by(Some("codex")), "agent:codex");
        assert_eq!(by(None), "agent:unknown");
        assert_eq!(stopped_by_itself("idle"), None);
        assert!(stopped_by_itself("exited").is_some());
    }
}
