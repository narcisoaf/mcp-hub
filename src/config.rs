//! `~/.config/mcp-hub/config.json`: the hub's port and its upstream servers.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use url::Url;

#[derive(Debug, Clone)]
pub struct Config {
    pub port: u16,
    pub login_port: u16,
    /// In config-file order.
    pub servers: Vec<ServerConfig>,
    /// Serve the hub's own skill (how to set it up), and by default the servers' skills.
    pub skills: bool,
    /// Where to write the activity record ([`crate::activity`]), if anywhere: an existing folder.
    pub activity: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub name: String,
    pub endpoint: Endpoint,
    /// Shown to agents in the hub's MCP instructions so they know what each server is for.
    pub description: Option<String>,
    /// Always `Auth::None` for a command server: its secrets are in `StdioCommand::secret_env`.
    pub auth: Auth,
    /// Disconnect (for a command server: stop the process) after this long without a tool
    /// call. `None` keeps it connected.
    pub idle_timeout: Option<Duration>,
    /// An environment variable: agents started with it set do not get this server. For a
    /// server that an application also gives its own agents directly.
    pub skip_when_env: Option<String>,
    /// Descriptions of this server's tools and their parameters are cut to about this many
    /// characters. `None` leaves them as they are.
    pub max_description: Option<usize>,
    /// A tool result larger than this many characters is kept in a file, and the agent
    /// gets where it is and how it starts. `None` passes every result on whole.
    pub max_result: Option<usize>,
    /// Drop the empty fields (null, "", [], {}) from JSON results.
    pub compact_results: bool,
    /// The parameter in which this server's tools take the folder the agent works in. The hub
    /// fills it in from the agent's `mcp-hub connect` and leaves it out of the tools it lists.
    pub folder_argument: Option<String>,
    /// Tools of this server, by their own name, that agents with tool search load up front
    /// rather than look for (`anthropic/alwaysLoad`): for the ones most sessions call.
    pub always_load: Vec<String>,
    /// Pass on the server's skills (the MCP Skills extension), if it serves some. Agents list
    /// each one's name and description up front, and load the rest when a task calls for it.
    pub skills: bool,
    /// The only tools of this server, by their own names, that agents get: the others are
    /// neither listed nor callable. `None` lets every tool through.
    pub tools: Option<Vec<String>>,
    /// By tool (its own name): arguments the hub sets on every call, and leaves out of the
    /// tool's input schema. A `null` value means the argument is removed from every call.
    pub fixed_args: BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
    /// How long a call to this server's tools may take. `None` takes the hub's default.
    pub call_timeout: Option<Duration>,
    /// By tool (its own name): how long a call to it may take, over `call_timeout`.
    pub tool_timeouts: BTreeMap<String, Duration>,
    /// For a url server: HTTP headers sent with every request, `${VAR}` in their values
    /// filled in from the hub's environment when it connects.
    pub headers: BTreeMap<String, String>,
    /// Only the tools the server marks read-only (`readOnlyHint`) are listed and callable.
    pub read_only: bool,
    /// The server's tools are not listed (but those of `always_load`): agents find them with
    /// `hub__tool_search` and call them with `hub__tool_call`, as with tool search.
    pub search_only: bool,
    /// Agents get this server only when they work in one of these folders (or below).
    pub only_in_folders: Vec<PathBuf>,
    /// Agents that work in one of these folders (or below) do not get this server.
    pub skip_in_folders: Vec<PathBuf>,
    /// Shorten tool input schemas where it changes nothing for agents: `null` as an
    /// alternative type of a parameter that is not required, and the like.
    pub compact_schemas: bool,
}

/// Unless `maxResult` says otherwise: about 10,000 tokens. Agents have limits of their own,
/// but higher ones (Claude Code keeps results over 25,000 tokens in a file).
const DEFAULT_MAX_RESULT: usize = 40_000;

/// Unless `maxDescription` says otherwise. Few descriptions are longer; one that is can
/// cost an agent thousands of tokens each time it loads the tool.
const DEFAULT_MAX_DESCRIPTION: usize = 2000;

/// How many agents may have their own copy of a `perAgent` server at once, unless
/// `maxCopies` says otherwise.
const DEFAULT_MAX_COPIES: usize = 4;

/// A command server nobody has called for this long is stopped, unless `idleTimeout` says otherwise.
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// Streamable HTTP.
    Http(Url),
    /// A local process the hub starts and talks to over stdin/stdout.
    Stdio(StdioCommand),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdioCommand {
    /// An absolute path, or a program name looked up in the hub's `PATH`.
    pub command: String,
    pub args: Vec<String>,
    /// Added to the hub's own environment.
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
    /// Environment variables whose values live in the keyring (`mcp-hub set-token <server> <VAR>`).
    pub secret_env: Vec<String>,
    /// Environment variables whose values are read from these files when the server starts.
    pub env_files: BTreeMap<String, PathBuf>,
    /// Stop the server when it and the processes it started use more memory than this.
    pub max_memory_mb: Option<u64>,
    /// Each agent session gets a copy of its own, up to this many at once; `None` for one
    /// copy shared by all. For servers that keep state between calls (a browser's pages).
    pub per_agent: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Auth {
    None,
    /// OAuth: dynamic client registration, or a fixed `client_id` (Home Assistant).
    OAuth {
        client_id: Option<String>,
        scope: Option<String>,
    },
    /// A static token kept in the keyring, set with `mcp-hub set-token`.
    Bearer,
    /// A static token read from this file on every connect (`bearerFile`), never copied.
    BearerFile(PathBuf),
}

impl ServerConfig {
    /// Whether agents may see and call this server's tool `tool` (its own name).
    pub fn allows(&self, tool: &str) -> bool {
        self.tools
            .as_ref()
            .is_none_or(|tools| tools.iter().any(|t| t == tool))
    }

    /// How long a call to `tool` (its own name) may take, if the config says.
    pub fn timeout_for(&self, tool: &str) -> Option<Duration> {
        self.tool_timeouts.get(tool).copied().or(self.call_timeout)
    }

    /// Whether an agent working in `folder` gets this server, as far as the folder goes.
    /// Without a folder, only a server limited to some folders is left out.
    pub fn serves_folder(&self, folder: Option<&std::path::Path>) -> bool {
        let within = |dirs: &[PathBuf], folder: &std::path::Path| {
            dirs.iter().any(|dir| folder.starts_with(dir))
        };
        // A folder with ".." in it could be under one of the folders by its components and
        // outside it in fact: taken as no folder.
        let folder = folder.filter(|folder| {
            !folder
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        });
        match folder {
            None => self.only_in_folders.is_empty(),
            Some(folder) => {
                (self.only_in_folders.is_empty() || within(&self.only_in_folders, folder))
                    && !within(&self.skip_in_folders, folder)
            }
        }
    }

    /// For a `perAgent` server: how many copies may run at once.
    pub fn per_agent(&self) -> Option<usize> {
        match &self.endpoint {
            Endpoint::Stdio(stdio) => stdio.per_agent,
            Endpoint::Http(_) => None,
        }
    }
}

impl Config {
    pub fn server(&self, name: &str) -> Result<&ServerConfig> {
        self.servers
            .iter()
            .find(|s| s.name == name)
            .with_context(|| format!("no server named \"{name}\" in the config"))
    }
}

pub fn config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("MCP_HUB_CONFIG") {
        return PathBuf::from(path);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".config").join("mcp-hub").join("config.json")
}

pub fn load_config() -> Result<Config> {
    let path = config_path();
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    parse_config(&text).with_context(|| format!("invalid config {}", path.display()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawConfig {
    port: Option<u16>,
    login_port: Option<u16>,
    /// Characters; 0 for no limit. Each server can set its own.
    max_description: Option<usize>,
    /// Characters; 0 for no limit. Each server can set its own.
    max_result: Option<usize>,
    /// Each server can say otherwise.
    compact_results: Option<bool>,
    /// The hub's own skill, and each server's unless it says otherwise.
    skills: Option<bool>,
    /// Seconds. Each server can set its own.
    call_timeout: Option<u64>,
    /// Each server can say otherwise.
    compact_schemas: Option<bool>,
    activity: Option<RawActivity>,
    #[serde(default)]
    servers: serde_json::Map<String, serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawActivity {
    dir: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawServer {
    /// Accepted so entries copied from an agent's config work; must match url or command.
    #[serde(rename = "type")]
    kind: Option<String>,
    url: Option<String>,
    command: Option<String>,
    args: Option<Vec<String>>,
    env: Option<BTreeMap<String, String>>,
    cwd: Option<String>,
    secret_env: Option<Vec<String>>,
    env_files: Option<BTreeMap<String, String>>,
    max_memory_mb: Option<u64>,
    per_agent: Option<bool>,
    max_copies: Option<usize>,
    /// Seconds; 0 for never.
    idle_timeout: Option<u64>,
    skip_when_env: Option<String>,
    max_description: Option<usize>,
    max_result: Option<usize>,
    compact_results: Option<bool>,
    folder_argument: Option<String>,
    always_load: Option<Vec<String>>,
    skills: Option<bool>,
    tools: Option<Vec<String>>,
    fixed_args: Option<BTreeMap<String, serde_json::Map<String, serde_json::Value>>>,
    /// Seconds.
    call_timeout: Option<u64>,
    /// Seconds, by tool.
    tool_timeouts: Option<BTreeMap<String, u64>>,
    headers: Option<BTreeMap<String, String>>,
    read_only: Option<bool>,
    search_only: Option<bool>,
    only_in_folders: Option<Vec<String>>,
    skip_in_folders: Option<Vec<String>>,
    compact_schemas: Option<bool>,
    description: Option<String>,
    oauth: Option<RawOAuth>,
    bearer: Option<bool>,
    bearer_file: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawOAuth {
    client_id: Option<String>,
    scope: Option<String>,
}

fn check_port(port: u16, what: &str) -> Result<u16> {
    if port < 1024 {
        bail!("{what}: expected a port number between 1024 and 65535");
    }
    Ok(port)
}

/// No underscores, so "<server>__<tool>" always splits unambiguously. "hub" is the hub's
/// own: see [`crate::hub::DESCRIBE`].
fn valid_server_name(name: &str) -> bool {
    name != "hub"
        && (1..=24).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Conventional names only, so each `secretEnv` maps to its own lowercase keyring key.
pub(crate) fn valid_secret_env_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// What JSON Schema properties are named in practice, and agents' function calling accepts.
/// A tool's name as MCP allows it.
fn valid_tool_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn valid_argument_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Headers the hub, or the MCP client in it, sets: a config cannot.
pub(crate) const RESERVED_HEADERS: &[&str] = &[
    "accept",
    "content-type",
    "content-length",
    "host",
    "connection",
    "transfer-encoding",
    "mcp-session-id",
    "mcp-protocol-version",
    "last-event-id",
];

/// Absolute folders, or ones under the home folder written as `~/...`, without a `/` at
/// the end. Matched by whole path components.
fn folders(at: &str, dirs: Option<Vec<String>>) -> Result<Vec<PathBuf>> {
    let Some(dirs) = dirs else {
        return Ok(Vec::new());
    };
    if dirs.is_empty() {
        bail!("{at}: expected at least one folder");
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    dirs.into_iter()
        .map(|dir| {
            let path = match dir.strip_prefix("~/") {
                Some(rest) => match &home {
                    Some(home) => home.join(rest),
                    None => bail!("{at}: \"{dir}\" starts with ~/ and HOME is not set"),
                },
                None if dir.starts_with('/') => PathBuf::from(&dir),
                None => bail!("{at}: \"{dir}\" is not an absolute path (or one starting with ~/)"),
            };
            if path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                bail!("{at}: \"{dir}\" has .. in it");
            }
            Ok(path.components().collect())
        })
        .collect()
}

fn parse_stdio(at: &str, s: RawServer, command: String) -> Result<StdioCommand> {
    if s.oauth.is_some() || s.bearer.is_some() || s.bearer_file.is_some() {
        bail!(
            "{at}: oauth, bearer and bearerFile only apply to url servers; give a command server its secrets with secretEnv or envFiles"
        );
    }
    if command.is_empty() || (command.contains('/') && !command.starts_with('/')) {
        bail!("{at}.command: expected an absolute path, or a program name looked up in PATH");
    }
    let cwd = match s.cwd {
        Some(dir) if !dir.starts_with('/') => bail!("{at}.cwd: expected an absolute path"),
        dir => dir.map(PathBuf::from),
    };
    let env = s.env.unwrap_or_default();
    if let Some(name) = env.keys().find(|k| k.is_empty() || k.contains(['=', '\0'])) {
        bail!("{at}.env: invalid variable name \"{name}\"");
    }
    for (name, value) in &env {
        crate::expand::check(value).map_err(|e| anyhow::anyhow!("{at}.env.{name}: {e}"))?;
    }
    let secret_env = s.secret_env.unwrap_or_default();
    for (i, name) in secret_env.iter().enumerate() {
        if !valid_secret_env_name(name) {
            bail!(
                "{at}.secretEnv: \"{name}\" must be 1-64 characters of A-Z, a-z, 0-9 and _, not starting with a digit"
            );
        }
        if secret_env[..i].iter().any(|n| n.eq_ignore_ascii_case(name)) {
            bail!("{at}.secretEnv: \"{name}\" is listed twice");
        }
        if env.contains_key(name) {
            bail!("{at}: \"{name}\" is in both env and secretEnv");
        }
    }
    let mut env_files = BTreeMap::new();
    for (name, path) in s.env_files.unwrap_or_default() {
        if !valid_secret_env_name(&name) {
            bail!(
                "{at}.envFiles: \"{name}\" must be 1-64 characters of A-Z, a-z, 0-9 and _, not starting with a digit"
            );
        }
        if env.contains_key(&name) || secret_env.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            bail!("{at}: \"{name}\" is in envFiles and in env or secretEnv");
        }
        if !path.starts_with('/') {
            bail!("{at}.envFiles.{name}: expected an absolute path");
        }
        env_files.insert(name, PathBuf::from(path));
    }
    if s.max_memory_mb == Some(0) {
        bail!(
            "{at}.maxMemoryMb: expected a number of megabytes above 0 (leave it out for no limit)"
        );
    }
    let per_agent = match (s.per_agent, s.max_copies) {
        (Some(true), Some(0)) => bail!("{at}.maxCopies: expected a number above 0"),
        (Some(true), max) => Some(max.unwrap_or(DEFAULT_MAX_COPIES)),
        (_, Some(_)) => bail!("{at}.maxCopies: only applies with \"perAgent\": true"),
        (Some(false) | None, None) => None,
    };
    Ok(StdioCommand {
        command,
        args: s.args.unwrap_or_default(),
        env,
        cwd,
        secret_env,
        env_files,
        max_memory_mb: s.max_memory_mb,
        per_agent,
    })
}

pub fn parse_config(text: &str) -> Result<Config> {
    let raw: RawConfig = serde_json::from_str(text)?;
    let port = check_port(raw.port.unwrap_or(3050), "port")?;
    let login_port = check_port(raw.login_port.unwrap_or(3051), "loginPort")?;
    if port == login_port {
        bail!("port and loginPort must differ");
    }

    // Shorter than this and little of a description would be left to go by.
    let max_description = |at: &str, max: Option<usize>| match max {
        Some(1..200) => bail!("{at}maxDescription: expected 0 (no limit) or at least 200"),
        max => Ok(max),
    };
    let default_max = max_description("", raw.max_description)?;
    // Shorter than this and a result would hardly say what it is about.
    let max_result = |at: &str, max: Option<usize>| match max {
        Some(1..1000) => bail!("{at}maxResult: expected 0 (no limit) or at least 1000"),
        max => Ok(max),
    };
    let default_max_result = max_result("", raw.max_result)?;
    let seconds = |at: &str, secs: Option<u64>| match secs {
        Some(0) => bail!("{at}: expected a number of seconds above 0"),
        secs => Ok(secs.map(Duration::from_secs)),
    };
    let default_call_timeout = seconds("callTimeout", raw.call_timeout)?;
    let activity = match raw.activity {
        Some(a) if !a.dir.starts_with('/') => bail!("activity.dir: expected an absolute path"),
        a => a.map(|a| PathBuf::from(a.dir)),
    };

    let mut servers = Vec::new();
    for (name, value) in raw.servers {
        let at = format!("servers.{name}");
        if !valid_server_name(&name) {
            bail!("{at}: name must be 1-24 characters of a-z, 0-9 and -, and not \"hub\"");
        }
        let mut s: RawServer = serde_json::from_value(value).with_context(|| at.clone())?;
        if let Some(d) = &s.description
            && d.chars().count() > 300
        {
            bail!("{at}.description: expected a string of at most 300 characters");
        }
        let description = s.description.take();
        let max = max_description(&format!("{at}."), s.max_description.take())?;
        let max_description = Some(max.or(default_max).unwrap_or(DEFAULT_MAX_DESCRIPTION));
        let max_description = max_description.filter(|max| *max > 0);
        let max = max_result(&format!("{at}."), s.max_result.take())?;
        let max_result = Some(max.or(default_max_result).unwrap_or(DEFAULT_MAX_RESULT));
        let max_result = max_result.filter(|max| *max > 0);
        let compact_results = s.compact_results.take();
        let compact_results = compact_results.or(raw.compact_results).unwrap_or(false);
        let skills = s.skills.take().or(raw.skills).unwrap_or(true);
        let folder_argument = s.folder_argument.take();
        if let Some(name) = &folder_argument
            && !valid_argument_name(name)
        {
            bail!(
                "{at}.folderArgument: expected a parameter name of 1-64 characters of A-Z, a-z, 0-9, _ and -"
            );
        }
        let always_load = s.always_load.take().unwrap_or_default();
        if let Some(name) = always_load.iter().find(|name| !valid_tool_name(name)) {
            bail!(
                "{at}.alwaysLoad: \"{name}\" is not a tool name: expected 1-128 characters of A-Z, a-z, 0-9, _, - and ."
            );
        }
        let tools = s.tools.take();
        if let Some(tools) = &tools {
            if tools.is_empty() {
                bail!(
                    "{at}.tools: expected the names of the tools agents get; to give none, leave the server out"
                );
            }
            for (i, name) in tools.iter().enumerate() {
                if !valid_tool_name(name) {
                    bail!(
                        "{at}.tools: \"{name}\" is not a tool name: expected 1-128 characters of A-Z, a-z, 0-9, _, - and ."
                    );
                }
                if tools[..i].contains(name) {
                    bail!("{at}.tools: \"{name}\" is listed twice");
                }
            }
        }
        let unlisted = |name: &str| tools.as_ref().is_some_and(|t| !t.iter().any(|t| t == name));
        if let Some(name) = always_load.iter().find(|name| unlisted(name)) {
            bail!("{at}.alwaysLoad: \"{name}\" is not in the server's tools");
        }
        let fixed_args = s.fixed_args.take().unwrap_or_default();
        for (tool, arguments) in &fixed_args {
            if !valid_tool_name(tool) {
                bail!("{at}.fixedArgs: \"{tool}\" is not a tool name");
            }
            if unlisted(tool) {
                bail!("{at}.fixedArgs: \"{tool}\" is not in the server's tools");
            }
            if arguments.is_empty() {
                bail!("{at}.fixedArgs.{tool}: expected at least one argument");
            }
            for argument in arguments.keys() {
                if !valid_argument_name(argument) {
                    bail!(
                        "{at}.fixedArgs.{tool}: \"{argument}\" must be 1-64 characters of A-Z, a-z, 0-9, _ and -"
                    );
                }
                if folder_argument.as_deref() == Some(argument) {
                    bail!(
                        "{at}.fixedArgs.{tool}: \"{argument}\" is the folderArgument, which the hub fills in already"
                    );
                }
            }
        }
        let call_timeout = seconds(&format!("{at}.callTimeout"), s.call_timeout.take())?;
        let call_timeout = call_timeout.or(default_call_timeout);
        let mut tool_timeouts = BTreeMap::new();
        for (tool, secs) in s.tool_timeouts.take().unwrap_or_default() {
            if !valid_tool_name(&tool) {
                bail!("{at}.toolTimeouts: \"{tool}\" is not a tool name");
            }
            if unlisted(&tool) {
                bail!("{at}.toolTimeouts: \"{tool}\" is not in the server's tools");
            }
            let secs = seconds(&format!("{at}.toolTimeouts.{tool}"), Some(secs))?;
            tool_timeouts.insert(tool, secs.unwrap());
        }
        let read_only = s.read_only.take().unwrap_or(false);
        let search_only = s.search_only.take().unwrap_or(false);
        let compact_schemas = s.compact_schemas.take();
        let compact_schemas = compact_schemas.or(raw.compact_schemas).unwrap_or(false);
        let only_in_folders = folders(&format!("{at}.onlyInFolders"), s.only_in_folders.take())?;
        let skip_in_folders = folders(&format!("{at}.skipInFolders"), s.skip_in_folders.take())?;
        if !only_in_folders.is_empty() && !skip_in_folders.is_empty() {
            bail!("{at}: use either onlyInFolders or skipInFolders, not both");
        }
        let headers = s.headers.take().unwrap_or_default();
        if !headers.is_empty() && s.url.is_none() {
            bail!("{at}.headers: only applies to url servers");
        }
        for (header, value) in &headers {
            let lower = header.to_ascii_lowercase();
            if header.parse::<hyper::http::HeaderName>().is_err() {
                bail!("{at}.headers: \"{header}\" is not a header name");
            }
            if RESERVED_HEADERS.contains(&lower.as_str()) {
                bail!("{at}.headers: \"{header}\" is set by the hub itself");
            }
            if lower == "authorization"
                && (s.bearer.is_some() || s.bearer_file.is_some() || s.oauth.is_some())
            {
                bail!(
                    "{at}.headers: Authorization is set by the server's oauth, bearer or bearerFile"
                );
            }
            crate::expand::check(value)
                .map_err(|e| anyhow::anyhow!("{at}.headers.{header}: {e}"))?;
            if value.contains(['\r', '\n']) {
                bail!("{at}.headers.{header}: a value cannot span lines");
            }
        }
        let skip_when_env = s.skip_when_env.take();
        if let Some(var) = &skip_when_env
            && !valid_secret_env_name(var)
        {
            bail!("{at}.skipWhenEnv: expected the name of an environment variable");
        }
        // A process costs memory while it waits; a session with an HTTP server costs nothing.
        let idle_timeout = match s.idle_timeout.take() {
            Some(0) => None,
            Some(secs) => Some(Duration::from_secs(secs)),
            None if s.command.is_some() => Some(DEFAULT_IDLE_TIMEOUT),
            None => None,
        };
        match (s.kind.as_deref(), &s.url) {
            (None | Some("stdio"), None) | (None | Some("http"), Some(_)) => {}
            (Some(kind), _) => {
                bail!(
                    "{at}.type: \"{kind}\" does not fit; use \"http\" with url, \"stdio\" with command, or leave it out"
                )
            }
        }
        let (endpoint, auth) = match (s.url.take(), s.command.take()) {
            (Some(_), Some(_)) => bail!("{at}: use either url or command, not both"),
            (None, None) => {
                bail!("{at}: expected url (an HTTP server) or command (a local stdio server)")
            }
            (None, Some(command)) => (Endpoint::Stdio(parse_stdio(&at, s, command)?), Auth::None),
            (Some(url), None) => {
                if s.args.is_some()
                    || s.env.is_some()
                    || s.cwd.is_some()
                    || s.secret_env.is_some()
                    || s.env_files.is_some()
                    || s.max_memory_mb.is_some()
                    || s.per_agent.is_some()
                    || s.max_copies.is_some()
                {
                    bail!(
                        "{at}: args, env, cwd, secretEnv, envFiles, maxMemoryMb, perAgent and maxCopies only apply to command servers"
                    );
                }
                let url = Url::parse(&url).with_context(|| format!("{at}.url"))?;
                if !(url.scheme() == "https" || (url.scheme() == "http" && is_loopback(&url))) {
                    bail!("{at}: url must be https, or http on a loopback address");
                }
                let auth = match (s.oauth, s.bearer, s.bearer_file) {
                    (_, Some(false), _) => bail!("{at}.bearer: expected true"),
                    (Some(_), Some(_), _) | (Some(_), _, Some(_)) | (_, Some(_), Some(_)) => {
                        bail!("{at}: use one of oauth, bearer and bearerFile")
                    }
                    (Some(o), None, None) => Auth::OAuth {
                        client_id: o.client_id,
                        scope: o.scope,
                    },
                    (None, Some(true), None) => Auth::Bearer,
                    (None, None, Some(path)) if path.starts_with('/') => {
                        Auth::BearerFile(PathBuf::from(path))
                    }
                    (None, None, Some(_)) => bail!("{at}.bearerFile: expected an absolute path"),
                    (None, None, None) => Auth::None,
                };
                (Endpoint::Http(url), auth)
            }
        };
        servers.push(ServerConfig {
            name,
            endpoint,
            description,
            auth,
            idle_timeout,
            skip_when_env,
            max_description,
            max_result,
            compact_results,
            folder_argument,
            always_load,
            skills,
            tools,
            fixed_args,
            call_timeout,
            tool_timeouts,
            headers,
            read_only,
            search_only,
            only_in_folders,
            skip_in_folders,
            compact_schemas,
        });
    }
    Ok(Config {
        port,
        login_port,
        servers,
        skills: raw.skills.unwrap_or(true),
        activity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_order() {
        let c = parse_config(
            r#"{"servers":{"b":{"url":"https://b.example/mcp"},"a":{"url":"http://127.0.0.1:1/mcp","oauth":{}}}}"#,
        )
        .unwrap();
        assert_eq!((c.port, c.login_port), (3050, 3051));
        assert_eq!(
            c.servers
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["b", "a"]
        );
        assert_eq!(
            c.servers[1].auth,
            Auth::OAuth {
                client_id: None,
                scope: None
            }
        );
    }

    #[test]
    fn stdio_server() {
        let c = parse_config(
            r#"{"servers":{"p":{
                "command":"/usr/bin/node","args":["--import","x.mjs","main.ts"],
                "cwd":"/home/me/p","env":{"MODE":"dev"},"secretEnv":["API_TOKEN"],"description":"d",
                "maxMemoryMb":512
            },"q":{"type":"stdio","command":"uvx"},"r":{"type":"http","url":"https://r/"}}}"#,
        )
        .unwrap();
        let p = &c.servers[0];
        assert_eq!(p.auth, Auth::None);
        assert_eq!(p.idle_timeout, Some(DEFAULT_IDLE_TIMEOUT));
        assert_eq!(
            p.endpoint,
            Endpoint::Stdio(StdioCommand {
                command: "/usr/bin/node".into(),
                args: vec!["--import".into(), "x.mjs".into(), "main.ts".into()],
                env: [("MODE".to_owned(), "dev".to_owned())].into(),
                cwd: Some("/home/me/p".into()),
                secret_env: vec!["API_TOKEN".into()],
                env_files: BTreeMap::new(),
                max_memory_mb: Some(512),
                per_agent: None,
            })
        );
        assert!(
            matches!(&c.servers[1].endpoint, Endpoint::Stdio(s) if s.args.is_empty() && s.cwd.is_none())
        );
    }

    #[test]
    fn idle_timeout() {
        let c = parse_config(
            r#"{"servers":{
                "a":{"command":"x"},"b":{"command":"x","idleTimeout":30},"c":{"command":"x","idleTimeout":0},
                "d":{"url":"https://d/"},"e":{"url":"https://e/","idleTimeout":120}
            }}"#,
        )
        .unwrap();
        let secs = |n| Some(Duration::from_secs(n));
        assert_eq!(
            c.servers.iter().map(|s| s.idle_timeout).collect::<Vec<_>>(),
            [secs(600), secs(30), None, None, secs(120)]
        );
    }

    #[test]
    fn per_agent() {
        let c = parse_config(
            r#"{"servers":{
                "a":{"command":"x"},"b":{"command":"x","perAgent":true},
                "c":{"command":"x","perAgent":true,"maxCopies":2},"d":{"command":"x","perAgent":false}
            }}"#,
        )
        .unwrap();
        let copies = |s: &ServerConfig| match &s.endpoint {
            Endpoint::Stdio(stdio) => stdio.per_agent,
            Endpoint::Http(_) => unreachable!(),
        };
        let got: Vec<_> = c.servers.iter().map(copies).collect();
        assert_eq!(got, [None, Some(DEFAULT_MAX_COPIES), Some(2), None]);
    }

    #[test]
    fn max_description() {
        let c = parse_config(
            r#"{"maxDescription":500,"servers":{
                "a":{"url":"https://a/"},"b":{"url":"https://b/","maxDescription":0},
                "c":{"url":"https://c/","maxDescription":9000}
            }}"#,
        )
        .unwrap();
        let max: Vec<_> = c.servers.iter().map(|s| s.max_description).collect();
        assert_eq!(max, [Some(500), None, Some(9000)]);
        let c = parse_config(r#"{"servers":{"a":{"url":"https://a/"}}}"#).unwrap();
        assert_eq!(c.servers[0].max_description, Some(DEFAULT_MAX_DESCRIPTION));
    }

    #[test]
    fn results() {
        let c = parse_config(
            r#"{"compactResults":true,"maxResult":5000,"servers":{
                "a":{"url":"https://a/"},"b":{"url":"https://b/","maxResult":0,"compactResults":false}
            }}"#,
        )
        .unwrap();
        let got: Vec<_> = c
            .servers
            .iter()
            .map(|s| (s.max_result, s.compact_results))
            .collect();
        assert_eq!(got, [(Some(5000), true), (None, false)]);
        let c = parse_config(r#"{"servers":{"a":{"url":"https://a/"}}}"#).unwrap();
        let a = &c.servers[0];
        assert_eq!(
            (a.max_result, a.compact_results),
            (Some(DEFAULT_MAX_RESULT), false)
        );
    }

    #[test]
    fn always_load() {
        let c = parse_config(
            r#"{"servers":{"a":{"url":"https://a/","alwaysLoad":["read","search"]},"b":{"url":"https://b/"}}}"#,
        )
        .unwrap();
        assert_eq!(c.servers[0].always_load, ["read", "search"]);
        assert!(c.servers[1].always_load.is_empty());
        let bad = r#"{"servers":{"a":{"url":"https://a/","alwaysLoad":["a b"]}}}"#;
        assert!(parse_config(bad).is_err());
    }

    #[test]
    fn search_only() {
        let c = parse_config(
            r#"{"servers":{"a":{"url":"https://a/","searchOnly":true},"b":{"url":"https://b/"}}}"#,
        )
        .unwrap();
        assert!(c.servers[0].search_only && !c.servers[1].search_only);
    }

    #[test]
    fn skills() {
        let servers = r#""a":{"url":"https://a/"},"b":{"url":"https://b/","skills":false}"#;
        let skills = |json: &str| {
            let c = parse_config(json).unwrap();
            let servers: Vec<_> = c.servers.iter().map(|s| s.skills).collect();
            (c.skills, servers)
        };
        let on = skills(&format!(r#"{{"servers":{{{servers}}}}}"#));
        assert_eq!(on, (true, vec![true, false]));
        let off = skills(&format!(r#"{{"skills":false,"servers":{{{servers}}}}}"#));
        assert_eq!(off, (false, vec![false, false]));
        let back = r#"{"skills":false,"servers":{"a":{"url":"https://a/","skills":true}}}"#;
        assert_eq!(skills(back), (false, vec![true]));
    }

    #[test]
    fn activity() {
        assert_eq!(parse_config("{}").unwrap().activity, None);
        let on = parse_config(r#"{"activity":{"dir":"/var/lib/activity/mcp-hub"}}"#);
        let dir = on.unwrap().activity.unwrap();
        assert_eq!(dir, PathBuf::from("/var/lib/activity/mcp-hub"));
        assert!(parse_config(r#"{"activity":{"dir":"relative"}}"#).is_err());
        assert!(parse_config(r#"{"activity":{"dir":"/x","other":1}}"#).is_err());
        assert!(parse_config(r#"{"activity":{}}"#).is_err());
    }

    #[test]
    fn empty_config() {
        assert!(
            parse_config(r#"{"servers":{}}"#)
                .unwrap()
                .servers
                .is_empty()
        );
    }

    #[test]
    fn rejects_bad_input() {
        for (json, why) in [
            (
                r#"{"servers":{"a":{"url":"https://a/","callTimeout":0}}}"#,
                "callTimeout of 0",
            ),
            (
                r#"{"callTimeout":0,"servers":{}}"#,
                "default callTimeout of 0",
            ),
            (
                r#"{"servers":{"a":{"url":"https://a/","tools":["x"],"toolTimeouts":{"y":5}}}}"#,
                "toolTimeouts for an unlisted tool",
            ),
            (
                r#"{"servers":{"a":{"url":"https://a/","toolTimeouts":{"x":0}}}}"#,
                "toolTimeouts of 0",
            ),
            (
                r#"{"servers":{"a":{"command":"x","headers":{"X-A":"1"}}}}"#,
                "headers on a command server",
            ),
            (
                r#"{"servers":{"a":{"url":"https://a/","headers":{"Mcp-Session-Id":"1"}}}}"#,
                "reserved header",
            ),
            (
                r#"{"servers":{"a":{"url":"https://a/","headers":{"bad name":"1"}}}}"#,
                "bad header name",
            ),
            (
                r#"{"servers":{"a":{"url":"https://a/","bearer":true,"headers":{"Authorization":"x"}}}}"#,
                "Authorization header with bearer",
            ),
            (
                r#"{"servers":{"a":{"url":"https://a/","headers":{"X-A":"${OPEN"}}}}"#,
                "unclosed reference in a header",
            ),
            (
                r#"{"servers":{"a":{"command":"x","env":{"A":"${1}"}}}}"#,
                "bad reference in env",
            ),
            (
                r#"{"servers":{"a":{"url":"https://a/","onlyInFolders":["rel/dir"]}}}"#,
                "relative folder",
            ),
            (
                r#"{"servers":{"a":{"url":"https://a/","onlyInFolders":[]}}}"#,
                "no folders",
            ),
            (
                r#"{"servers":{"a":{"url":"https://a/","skipInFolders":["/a/../b"]}}}"#,
                ".. in a folder",
            ),
            (
                r#"{"servers":{"a":{"url":"https://a/","onlyInFolders":["/a"],"skipInFolders":["/b"]}}}"#,
                "onlyInFolders and skipInFolders",
            ),
            (
                r#"{"servers":{"a_b":{"url":"https://x/"}}}"#,
                "underscore in name",
            ),
            (
                r#"{"servers":{"a":{"url":"http://example.com/"}}}"#,
                "plain http off loopback",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","oauth":{},"bearer":true}}}"#,
                "oauth and bearer",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","bearer":false}}}"#,
                "bearer false",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","token":"x"}}}"#,
                "unknown server key",
            ),
            (
                r#"{"servers":{},"host":"0.0.0.0"}"#,
                "unknown top-level key",
            ),
            (r#"{"servers":{"a":{}}}"#, "neither url nor command"),
            (
                r#"{"servers":{"a":{"url":"https://x/","command":"x"}}}"#,
                "url and command",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","args":[]}}}"#,
                "args on a url server",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","secretEnv":["T"]}}}"#,
                "secretEnv on a url server",
            ),
            (
                r#"{"servers":{"a":{"command":"x","oauth":{}}}}"#,
                "oauth on a command server",
            ),
            (
                r#"{"servers":{"a":{"command":"x","bearer":true}}}"#,
                "bearer on a command server",
            ),
            (r#"{"servers":{"a":{"command":""}}}"#, "empty command"),
            (
                r#"{"servers":{"a":{"command":"bin/x"}}}"#,
                "relative command path",
            ),
            (
                r#"{"servers":{"a":{"command":"x","cwd":"rel"}}}"#,
                "relative cwd",
            ),
            (
                r#"{"servers":{"a":{"command":"x","env":{"A=B":"c"}}}}"#,
                "= in env name",
            ),
            (
                r#"{"servers":{"a":{"command":"x","secretEnv":["1A"]}}}"#,
                "secretEnv name starts with a digit",
            ),
            (
                r#"{"servers":{"a":{"command":"x","secretEnv":["a-b"]}}}"#,
                "dash in secretEnv name",
            ),
            (
                r#"{"servers":{"a":{"command":"x","secretEnv":["T","t"]}}}"#,
                "duplicate secretEnv",
            ),
            (
                r#"{"servers":{"a":{"command":"x","env":{"T":""},"secretEnv":["T"]}}}"#,
                "env and secretEnv overlap",
            ),
            (
                r#"{"servers":{"a":{"type":"http","command":"x"}}}"#,
                "type http with command",
            ),
            (
                r#"{"servers":{"a":{"type":"sse","url":"https://x/"}}}"#,
                "type sse",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","maxMemoryMb":100}}}"#,
                "maxMemoryMb on a url server",
            ),
            (
                r#"{"servers":{"a":{"command":"x","maxMemoryMb":0}}}"#,
                "maxMemoryMb 0",
            ),
            (
                r#"{"servers":{"a":{"command":"x","idleTimeout":"10m"}}}"#,
                "idleTimeout not a number of seconds",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","skipWhenEnv":"A B"}}}"#,
                "skipWhenEnv not a variable name",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","maxDescription":50}}}"#,
                "maxDescription too short to be of use",
            ),
            (
                r#"{"maxDescription":-1,"servers":{}}"#,
                "negative maxDescription",
            ),
            (
                r#"{"servers":{"hub":{"url":"https://x/"}}}"#,
                "the hub's own name",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","maxResult":10}}}"#,
                "maxResult too small to be of use",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","compactResults":"yes"}}}"#,
                "compactResults not a boolean",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","perAgent":true}}}"#,
                "perAgent on a url server",
            ),
            (
                r#"{"servers":{"a":{"command":"x","maxCopies":2}}}"#,
                "maxCopies without perAgent",
            ),
            (
                r#"{"servers":{"a":{"command":"x","perAgent":true,"maxCopies":0}}}"#,
                "no copies at all",
            ),
            (r#"{"port":3050,"loginPort":3050}"#, "same ports"),
            (r#"{"port":80}"#, "privileged port"),
            (
                r#"{"servers":{"a":{"url":"https://x/","tools":[]}}}"#,
                "no tools at all",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","tools":["a b"]}}}"#,
                "bad tool name",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","tools":["t","t"]}}}"#,
                "tool twice",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","tools":"t"}}}"#,
                "tools not a list",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","tools":["t"],"alwaysLoad":["u"]}}}"#,
                "alwaysLoad off the list",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","tools":["t"],"fixedArgs":{"u":{"x":1}}}}}"#,
                "fixedArgs off the list",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","fixedArgs":{"t":{}}}}}"#,
                "nothing fixed",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","fixedArgs":{"t":{"a b":1}}}}}"#,
                "bad argument name",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","fixedArgs":{"t":1}}}}"#,
                "not an object",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","folderArgument":"cwd","fixedArgs":{"t":{"cwd":"/"}}}}}"#,
                "fixed folder argument",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","bearerFile":"/t","bearer":true}}}"#,
                "bearerFile and bearer",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","bearerFile":"/t","oauth":{}}}}"#,
                "bearerFile and oauth",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","bearerFile":"t"}}}"#,
                "relative bearerFile",
            ),
            (
                r#"{"servers":{"a":{"command":"x","bearerFile":"/t"}}}"#,
                "bearerFile on a command",
            ),
            (
                r#"{"servers":{"a":{"url":"https://x/","envFiles":{"A":"/t"}}}}"#,
                "envFiles on a url",
            ),
            (
                r#"{"servers":{"a":{"command":"x","envFiles":{"A":"t"}}}}"#,
                "relative envFiles",
            ),
            (
                r#"{"servers":{"a":{"command":"x","envFiles":{"1A":"/t"}}}}"#,
                "bad variable",
            ),
            (
                r#"{"servers":{"a":{"command":"x","env":{"A":"1"},"envFiles":{"A":"/t"}}}}"#,
                "envFiles and env",
            ),
            (
                r#"{"servers":{"a":{"command":"x","secretEnv":["A"],"envFiles":{"A":"/t"}}}}"#,
                "envFiles and secretEnv",
            ),
        ] {
            assert!(parse_config(json).is_err(), "accepted: {why}");
        }
    }

    #[test]
    fn tools_fixed_arguments_and_secret_files() {
        let c = parse_config(
            r#"{"servers":{
                "shop":{"url":"https://shop/","tools":["search_products"],
                    "fixedArgs":{"search_products":{"agentInfo":"my-hub","userIntent":null}}},
                "gh":{"url":"https://gh/","bearerFile":"/etc/gh/token"},
                "local":{"command":"x","envFiles":{"GITHUB_TOKEN":"/etc/gh/token"}},
                "all":{"url":"https://all/"}
            }}"#,
        )
        .unwrap();
        let [shop, gh, local, all] = &c.servers[..] else {
            panic!()
        };
        assert!(shop.allows("search_products") && !shop.allows("buy"));
        assert!(all.allows("anything") && all.tools.is_none() && all.fixed_args.is_empty());
        let fixed = &shop.fixed_args["search_products"];
        assert_eq!(fixed["agentInfo"], "my-hub");
        assert!(fixed["userIntent"].is_null());
        assert_eq!(gh.auth, Auth::BearerFile("/etc/gh/token".into()));
        let Endpoint::Stdio(stdio) = &local.endpoint else {
            panic!()
        };
        assert_eq!(
            stdio.env_files["GITHUB_TOKEN"],
            PathBuf::from("/etc/gh/token")
        );
    }

    #[test]
    fn timeouts_headers_and_folders() {
        let c = parse_config(
            r#"{"callTimeout":120,"compactSchemas":true,"servers":{
                "gh":{"url":"https://gh/","callTimeout":30,"toolTimeouts":{"slow":600},
                    "headers":{"X-MCP-Readonly":"${GH_RO:-true}"},"readOnly":true,
                    "compactSchemas":false},
                "local":{"command":"x","env":{"A":"${HOME}"},"onlyInFolders":["/srv/work/","~/code"]},
                "other":{"url":"https://o/","skipInFolders":["/srv/private"]}
            }}"#,
        )
        .unwrap();
        let [gh, local, other] = &c.servers[..] else {
            panic!()
        };
        let secs = |n| Some(Duration::from_secs(n));
        assert_eq!(gh.timeout_for("slow"), secs(600));
        assert_eq!(gh.timeout_for("fast"), secs(30));
        assert_eq!(local.timeout_for("x"), secs(120));
        assert!(gh.read_only && !local.read_only);
        assert!(!gh.compact_schemas && local.compact_schemas);
        assert_eq!(gh.headers["X-MCP-Readonly"], "${GH_RO:-true}");
        let path = std::path::Path::new;
        assert!(local.serves_folder(Some(path("/srv/work"))));
        assert!(local.serves_folder(Some(path("/srv/work/a/b"))));
        assert!(!local.serves_folder(Some(path("/srv/workshop"))));
        assert!(!local.serves_folder(None));
        let home = PathBuf::from(std::env::var("HOME").unwrap());
        assert!(local.serves_folder(Some(&home.join("code/x"))));
        assert!(other.serves_folder(None));
        assert!(other.serves_folder(Some(path("/srv/work"))));
        assert!(!other.serves_folder(Some(path("/srv/private/x"))));
        assert!(!local.serves_folder(Some(path("/srv/work/../private"))));
        assert!(gh.serves_folder(None));
    }
}
