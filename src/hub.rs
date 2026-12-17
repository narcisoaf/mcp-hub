//! Merges the tools of several upstreams under "<server>__<tool>" names.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        DiscoverResult, GetSkillRequestParams, GetSkillResult, Implementation,
        InitializeRequestParams, InitializeResult, JsonObject, ListResourcesResult,
        ListSkillsResult, ListToolsResult, PaginatedRequestParams, ReadResourceRequestParams,
        ReadResourceResponse, ReadResourceResult, Resource, ResourcesCapability,
        SKILLS_EXTENSION_ID, ServerCapabilities, ServerConfig, Skill, SkillResources, Tool,
    },
    service::RequestContext,
};
use serde_json::{Map, Value, json};

use crate::stats::Stats;
use crate::upstream::{Caller, Upstream, UpstreamError};

pub const SEP: &str = "__";

/// Request header naming the servers, separated by commas, that this client is not to get.
/// Sent by `mcp-hub connect` and `mcp-hub headers` for servers with `skipWhenEnv`.
pub const SKIP_HEADER: &str = "x-mcp-hub-skip";

/// Request header naming the agent behind `mcp-hub connect`, which has no `User-Agent`
/// of its own to go by.
pub const CLIENT_HEADER: &str = "x-mcp-hub-client";

/// Request header naming the agent session behind `mcp-hub connect`, which gets its own copy
/// of the `perAgent` servers. See [`crate::connect::session_id`].
pub const SESSION_HEADER: &str = "x-mcp-hub-session";

/// Request header with the folder the agent works in, percent-encoded: the working directory
/// of `mcp-hub connect`, which the agent starts there. The hub gives it to the servers with a
/// `folderArgument` in their calls, so that agents need not.
pub const FOLDER_HEADER: &str = "x-mcp-hub-folder";

/// `path` as a header value: every byte but letters, digits and `/-._~` as `%XX`.
pub fn encode_folder(path: &[u8]) -> String {
    let mut out = String::with_capacity(path.len());
    for &b in path {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The folder an agent names in its request's headers: an absolute path, as UTF-8.
pub fn folder(headers: &hyper::HeaderMap) -> Option<String> {
    let value = headers.get(FOLDER_HEADER)?.as_bytes();
    let mut bytes = Vec::with_capacity(value.len());
    let mut at = 0;
    while at < value.len() {
        if value[at] == b'%' {
            let hex = std::str::from_utf8(value.get(at + 1..at + 3)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            bytes.push(value[at]);
            at += 1;
        }
    }
    let path = String::from_utf8(bytes).ok()?;
    let usable = path.starts_with('/') && path.len() <= 4096 && !path.contains('\0');
    usable.then_some(path)
}

/// The session an agent names in its request's headers, if it is one `mcp-hub connect` makes.
pub fn session(headers: &hyper::HeaderMap) -> Option<String> {
    let value = headers.get(SESSION_HEADER)?.to_str().ok()?;
    let usable = (1..=80).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    usable.then(|| value.to_owned())
}

/// What a request says about the client that sent it.
#[derive(Default)]
struct Client {
    /// Names of the servers left out for it.
    skip: Vec<String>,
    /// What the agent calls itself, as "claude-code/2.1.0".
    name: Option<String>,
    /// Its session, for the servers that give each one a copy of its own.
    session: Option<String>,
    /// The folder it works in, for the servers with a `folderArgument`.
    folder: Option<String>,
    /// What it can ask its user, if it speaks MCP 2026-07-28: the servers that speak it too
    /// may then ask it for input. See [`crate::upstream::Caller::asks`].
    asks: Option<rmcp::model::ClientCapabilities>,
    /// Whether it asked for tool search instead of every tool: see [`crate::search`].
    search: bool,
}

impl Client {
    fn of(context: &RequestContext<RoleServer>) -> Self {
        // rmcp hands over the HTTP request each MCP request came in.
        let Some(http) = context.extensions.get::<hyper::http::request::Parts>() else {
            return Self::default();
        };
        let header = |name| http.headers.get(name).and_then(|value| value.to_str().ok());
        let name = header(CLIENT_HEADER).or_else(|| header("user-agent"));
        // Only an agent of 2026-07-28 can be asked through the hub. An older one would be
        // asked with a request of the server's own, which takes a session the hub does not keep.
        let modern = context.meta.protocol_version();
        let modern = modern.is_some_and(|version| !version.has_initialize());
        Self {
            skip: skipped(&http.headers),
            name: name.map(|name| name.chars().take(80).collect()),
            session: session(&http.headers),
            folder: folder(&http.headers),
            asks: modern.then(|| context.meta.client_capabilities()).flatten(),
            search: crate::search::asked(&http.headers),
        }
    }

    /// The folder to give `upstream`'s calls, under the argument it takes it in: only for a
    /// server with a `folderArgument`, and an agent that said where it works.
    fn folder_for<'a>(&'a self, upstream: &'a Upstream) -> Option<(&'a str, &'a str)> {
        let argument = upstream.server.folder_argument.as_deref()?;
        Some((argument, self.folder.as_deref()?))
    }

    /// The servers left out, for an event; nothing when there are none.
    fn skipped(&self) -> Option<&[String]> {
        (!self.skip.is_empty()).then_some(&self.skip[..])
    }

    /// Which session an event is from, so that `mcp-hub stats` can count sessions: the random
    /// end of the name `mcp-hub connect` gives it, shortened.
    fn session_tag(&self) -> Option<&str> {
        self.session.as_deref().map(session_tag)
    }

    fn skips(&self, upstream: &Upstream) -> bool {
        self.skip.iter().any(|name| name == upstream.name()) || self.outside(upstream)
    }

    /// Whether the folder this agent works in leaves `upstream` out (`onlyInFolders`,
    /// `skipInFolders`).
    fn outside(&self, upstream: &Upstream) -> bool {
        let folder = self.folder.as_deref().map(std::path::Path::new);
        !upstream.server.serves_folder(folder)
    }
}

/// The tag of `session` in the records: the random end of the name `mcp-hub connect` gives it,
/// shortened.
fn session_tag(session: &str) -> &str {
    let random = session.rsplit('.').next().unwrap_or(session);
    &random[..random.len().min(8)]
}

/// The servers an agent asks to leave out, from its request's headers.
pub fn skipped(headers: &hyper::HeaderMap) -> Vec<String> {
    let value = headers.get(SKIP_HEADER).and_then(|v| v.to_str().ok());
    let names = value.unwrap_or_default().split(',');
    let names = names.map(|name| name.trim().to_owned());
    names.filter(|name| !name.is_empty()).collect()
}

/// What Claude, Codex and Cursor accept as a tool name.
fn usable_tool_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The hub's own tool: the descriptions it cut short, in full. Listed while there are any.
pub const DESCRIBE: &str = "hub__describe";

/// In a tools/list result's `_meta`: the version of the list (see [`Hub::tools_version`]).
pub const TOOLS_META: &str = "dev.mcp-hub/tools";

/// How long an agent of MCP 2026-07-28 may keep the hub's tool list and instructions without
/// asking again (`ttlMs`): as long as the hub keeps each server's list. Not while servers are
/// still starting, whose tools are yet to come. `mcp-hub connect` tells agents of changes
/// sooner. Older agents get no such hint.
const LIST_TTL_MS: u64 = 300_000;

/// `text` cut to about `max` characters, where a paragraph or a line ends if one does
/// nearby, with a note saying where the rest is. `None` if it is short enough as it is.
fn cut(text: &str, max: usize, tool: &str) -> Option<String> {
    // The note takes room too: something only just too long is better left whole.
    let (end, _) = text.char_indices().nth(max + max / 10)?;
    let (end, _) = text[..end].char_indices().nth(max)?;
    let head = &text[..end];
    let at = ["\n\n", "\n", " "].iter().find_map(|sep| {
        let at = head.rfind(sep)?;
        (at >= end / 2).then_some(at)
    });
    let head = head[..at.unwrap_or(end)].trim_end();
    let rest = text[head.len()..].chars().count();
    Some(format!(
        "{head}\n\n[mcp-hub cut the rest, {rest} more characters. To read all of it, \
         call {DESCRIBE} with {{\"tool\": \"{tool}\"}}.]"
    ))
}

/// Cut every description in a tool's input schema, noting in `full` what each was, under
/// the parameter it belongs to.
fn cut_schema(
    schema: &mut Value,
    path: &mut Vec<String>,
    max: usize,
    tool: &str,
    full: &mut Vec<(String, String)>,
) {
    match schema {
        Value::Object(members) => {
            for (key, value) in members.iter_mut() {
                if key == "description"
                    && let Value::String(text) = value
                {
                    if let Some(short) = cut(text, max, tool) {
                        full.push((path.join("."), std::mem::replace(text, short)));
                    }
                    continue;
                }
                // The words of JSON Schema itself say nothing about where this is.
                let named = !matches!(key.as_str(), "properties" | "items" | "$defs");
                if named {
                    path.push(key.clone());
                }
                cut_schema(value, path, max, tool, full);
                if named {
                    path.pop();
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                cut_schema(item, path, max, tool, full);
            }
        }
        _ => {}
    }
}

/// An upstream's tools as the hub lists them.
pub(crate) struct Listed {
    pub tools: Vec<Tool>,
    /// By hub name, the descriptions that were cut, in full: the tool's own under "",
    /// a parameter's under its name.
    pub full: HashMap<String, Vec<(String, String)>>,
    /// How many input schemas `compactSchemas` made shorter.
    pub compacted: usize,
}

/// Whether agents get `tool` of the server `config` is for: if its `tools` lists it and, for
/// a `readOnly` server, the server marks it read-only.
pub fn lets_through(config: &crate::config::ServerConfig, tool: &Tool) -> bool {
    let read_only = || {
        let hint = tool.annotations.as_ref().and_then(|a| a.read_only_hint);
        hint == Some(true)
    };
    config.allows(&tool.name) && (!config.read_only || read_only())
}

/// An upstream's tools under their hub names: only those its `tools` lets through, without
/// those whose name agents would reject, without the arguments `fixedArgs` sets, and with
/// descriptions cut to `maxDescription` characters. Fails if a schema cannot be cleanly
/// rid of a fixed argument: better no tools than ones that ask agents for it.
pub(crate) fn hub_tools(
    config: &crate::config::ServerConfig,
    tools: &[Tool],
) -> Result<Listed, String> {
    let server = config.name.as_str();
    let mut listed = Listed {
        tools: Vec::with_capacity(tools.len()),
        full: HashMap::new(),
        compacted: 0,
    };
    for tool in tools {
        if !lets_through(config, tool) {
            continue;
        }
        let name = format!("{server}{SEP}{}", tool.name);
        if !usable_tool_name(&name) {
            tracing::warn!(
                "[{server}] skipping tool with unusable name: {:?}",
                tool.name
            );
            continue;
        }
        let mut tool = match config.fixed_args.get(tool.name.as_ref()) {
            Some(fixed) => without_fixed_arguments(tool, fixed)
                .map_err(|e| format!("fixedArgs.{}: {e}", tool.name))?,
            None => tool.clone(),
        };
        if config.compact_schemas {
            let mut schema = Value::Object((*tool.input_schema).clone());
            if compact_schema(&mut schema, true)
                && let Value::Object(schema) = schema
            {
                tool.input_schema = Arc::new(schema);
                listed.compacted += 1;
            }
        }
        if let Some(max) = config.max_description {
            let mut full = Vec::new();
            if let Some(text) = &mut tool.description
                && let Some(short) = cut(text, max, &name)
            {
                full.push((String::new(), std::mem::replace(text, short.into()).into()));
            }
            let mut schema = Value::Object((*tool.input_schema).clone());
            cut_schema(&mut schema, &mut Vec::new(), max, &name, &mut full);
            if let Value::Object(schema) = schema
                && full.iter().any(|(parameter, _)| !parameter.is_empty())
            {
                tool.input_schema = Arc::new(schema);
            }
            if !full.is_empty() {
                listed.full.insert(name.clone(), full);
            }
        }
        tool.name = name.into();
        listed.tools.push(tool);
    }
    Ok(listed)
}

/// From a server's tools, under their own names: how many agents get (or why the server
/// could not say), the tools it offers that its `tools` leaves out, and the tools the config
/// names (in `tools` or `fixedArgs`) that it does not offer.
pub fn tool_report(
    config: &crate::config::ServerConfig,
    listed: Result<Vec<Tool>, UpstreamError>,
) -> (Result<usize, String>, Vec<String>, Vec<String>) {
    let tools = match listed {
        Ok(tools) => tools,
        Err(e) => return (Err(e.to_string()), Vec::new(), Vec::new()),
    };
    let unlisted: Vec<String> = tools
        .iter()
        .filter(|t| !config.allows(&t.name))
        .map(|t| t.name.to_string())
        .collect();
    let mut missing = Vec::new();
    for name in config
        .tools
        .iter()
        .flatten()
        .chain(config.fixed_args.keys())
    {
        if !tools.iter().any(|t| t.name == name.as_str()) && !missing.contains(name) {
            missing.push(name.clone());
        }
    }
    let count = tools.iter().filter(|t| lets_through(config, t)).count();
    (Ok(count), unlisted, missing)
}

/// Whether a tool's error result says it was called with arguments it does not take.
fn bad_arguments(result: &CallToolResult) -> bool {
    const SIGNS: &[&str] = &[
        "invalid argument",
        "invalid params",
        "invalid parameter",
        "invalid input",
        "input validation",
        "validation error",
        "unexpected keyword argument",
        "unknown argument",
        "unknown parameter",
        "missing required",
        "is a required property",
        "required property",
        "field required",
        "additional properties",
    ];
    result.content.iter().take(3).any(|block| {
        block.as_text().is_some_and(|t| {
            let text: String = t.text.chars().take(2000).collect::<String>().to_lowercase();
            SIGNS.iter().any(|sign| text.contains(sign))
        })
    })
}

/// "mcp-hub: <tool> takes: a (string, required), b (integer)", from its input schema; `None`
/// for a schema without properties.
fn accepted_arguments(hub_name: &str, schema: &JsonObject) -> Option<String> {
    let Some(Value::Object(properties)) = schema.get("properties") else {
        return None;
    };
    let required = |name: &str| {
        let list = schema.get("required").and_then(Value::as_array);
        list.is_some_and(|r| r.iter().any(|n| n.as_str() == Some(name)))
    };
    let kind = |p: &Value| -> Option<String> {
        let p = p.as_object()?;
        if let Some(values) = p.get("enum").and_then(Value::as_array) {
            let values: Vec<String> = values.iter().take(8).map(|v| v.to_string()).collect();
            return Some(format!("one of {}", values.join(", ")));
        }
        match p.get("type")? {
            Value::String(t) if t == "array" => {
                let item = p
                    .get("items")
                    .and_then(|i| i.get("type"))
                    .and_then(Value::as_str);
                Some(item.map_or("array".into(), |i| format!("array of {i}")))
            }
            Value::String(t) => Some(t.clone()),
            Value::Array(ts) => {
                let ts: Vec<&str> = ts.iter().filter_map(Value::as_str).collect();
                Some(ts.join(" or "))
            }
            _ => None,
        }
    };
    let arguments: Vec<String> = properties
        .iter()
        .map(|(name, p)| {
            let mut about: Vec<String> = kind(p).into_iter().collect();
            if required(name) {
                about.push("required".into());
            }
            match about.is_empty() {
                true => name.clone(),
                false => format!("{name} ({})", about.join(", ")),
            }
        })
        .collect();
    if arguments.is_empty() {
        return Some(format!("mcp-hub: {hub_name} takes no arguments."));
    }
    Some(format!(
        "mcp-hub: {hub_name} takes these arguments, and no others: {}.",
        arguments.join("; ")
    ))
}

/// Make `schema` shorter where that changes nothing for an agent; says whether it did. For a
/// parameter that is not required: `null` as one of its types, a `null` default, and a
/// title that only repeats its name. Also `$schema` at the top. Leaves alone what it does not
/// know for sure.
fn compact_schema(schema: &mut Value, top: bool) -> bool {
    let Value::Object(members) = schema else {
        return false;
    };
    let mut changed = top && members.remove("$schema").is_some();
    let required: Vec<String> = members
        .get("required")
        .and_then(Value::as_array)
        .map(|r| {
            r.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    if let Some(Value::Object(properties)) = members.get_mut("properties") {
        for (name, property) in properties.iter_mut() {
            if !required.contains(name) {
                changed |= optional_without_null(property);
            }
            if let Value::Object(p) = property
                && let Some(Value::String(title)) = p.get("title")
                && same_words(title, name)
            {
                p.remove("title");
                changed = true;
            }
            changed |= compact_schema(property, false);
        }
    }
    for key in ["$defs", "definitions"] {
        if let Some(Value::Object(defs)) = members.get_mut(key) {
            for def in defs.values_mut() {
                changed |= compact_schema(def, false);
            }
        }
    }
    // Not into `not`: dropping a `null` there would let through what it turns away.
    for key in ["items", "additionalProperties"] {
        if let Some(sub) = members.get_mut(key) {
            changed |= compact_schema(sub, false);
        }
    }
    for key in ["anyOf", "oneOf", "allOf", "prefixItems", "items"] {
        if let Some(Value::Array(subs)) = members.get_mut(key) {
            for sub in subs {
                changed |= compact_schema(sub, false);
            }
        }
    }
    changed
}

/// For a parameter that may be left out: the `null` it may also be is one more way to leave
/// it out, which agents do not need.
fn optional_without_null(property: &mut Value) -> bool {
    let Value::Object(p) = property else {
        return false;
    };
    let mut changed = false;
    if p.get("default").is_some_and(Value::is_null) {
        p.remove("default");
        changed = true;
    }
    if let Some(Value::Array(types)) = p.get_mut("type")
        && types.len() > 1
        && types.iter().any(|t| t == "null")
    {
        types.retain(|t| t != "null");
        if types.len() == 1 {
            let only = types.pop().unwrap();
            p.insert("type".into(), only);
        }
        changed = true;
    }
    for key in ["anyOf", "oneOf"] {
        let Some(Value::Array(branches)) = p.get(key) else {
            continue;
        };
        let is_null = |b: &Value| *b == json!({"type": "null"});
        if branches.len() < 2 || !branches.iter().any(is_null) {
            continue;
        }
        let rest: Vec<Value> = branches.iter().filter(|b| !is_null(b)).cloned().collect();
        if let [Value::Object(only)] = &rest[..] {
            // Merged into the parameter itself, unless that would put one keyword twice.
            if only.keys().all(|k| !p.contains_key(k)) {
                p.remove(key);
                p.extend(only.clone());
                changed = true;
                continue;
            }
        }
        p.insert(key.into(), Value::Array(rest));
        changed = true;
    }
    changed
}

/// A title like "User Id" for a parameter named "user_id" says nothing more.
fn same_words(title: &str, name: &str) -> bool {
    let words = |s: &str| {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    words(title) == words(name)
}

/// Schema keywords next to which removing a property may change what the schema means, or
/// leave the argument asked for elsewhere.
const UNEDITABLE: &[&str] = &[
    "$ref",
    "$dynamicRef",
    "anyOf",
    "oneOf",
    "allOf",
    "not",
    "if",
    "then",
    "else",
    "dependencies",
    "dependentRequired",
    "dependentSchemas",
    "patternProperties",
];

/// `tool` without the arguments the hub sets (or removes) on every call.
fn without_fixed_arguments(tool: &Tool, fixed: &Map<String, Value>) -> Result<Tool, String> {
    let schema = &tool.input_schema;
    if let Some(keyword) = UNEDITABLE.iter().find(|k| schema.contains_key(**k)) {
        return Err(format!(
            "its input schema uses \"{keyword}\", which the hub does not edit; leave the tool out of fixedArgs"
        ));
    }
    let Some(Value::Object(properties)) = schema.get("properties") else {
        return Err("its input schema has no properties".into());
    };
    let required = |argument: &str| {
        schema
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|r| r.iter().any(|name| name.as_str() == Some(argument)))
    };
    let mut tool = tool.clone();
    for (argument, value) in fixed {
        if !properties.contains_key(argument) {
            return Err(format!("the tool has no argument \"{argument}\""));
        }
        if value.is_null() && required(argument) {
            return Err(format!(
                "\"{argument}\" is required by the server, so it cannot be left out (null)"
            ));
        }
        tool = without_argument(&tool, argument);
    }
    Ok(tool)
}

/// Set on `arguments` what `fixedArgs` says for `tool`, over whatever the agent sent.
fn fix_arguments(
    config: &crate::config::ServerConfig,
    tool: &str,
    arguments: &mut Option<Map<String, Value>>,
) {
    let Some(fixed) = config.fixed_args.get(tool) else {
        return;
    };
    let arguments = arguments.get_or_insert_default();
    for (argument, value) in fixed {
        match value {
            Value::Null => arguments.remove(argument),
            value => arguments.insert(argument.clone(), value.clone()),
        };
    }
}

/// In a tool's `_meta`: Claude Code loads the tool up front instead of through tool search.
const ALWAYS_LOAD_META: &str = "anthropic/alwaysLoad";

/// Mark `tool` to be loaded up front by agents with tool search: see `alwaysLoad`.
fn always_load(tool: &mut Tool) {
    let meta = tool.meta.get_or_insert_with(Default::default);
    meta.0
        .insert(ALWAYS_LOAD_META.to_owned(), Value::Bool(true));
}

/// `tool` without its parameter `argument`, which the hub fills in itself. Also without the
/// `properties` and `required` that leaves empty, as a server's tool that takes nothing else
/// was before a relay added the parameter. A tool without it is passed on as it came.
fn without_argument(tool: &Tool, argument: &str) -> Tool {
    let schema = &tool.input_schema;
    let has = |key| {
        let found = schema.get(key);
        match found {
            Some(Value::Object(members)) => members.contains_key(argument),
            Some(Value::Array(items)) => items.iter().any(|i| i.as_str() == Some(argument)),
            _ => false,
        }
    };
    if !has("properties") && !has("required") {
        return tool.clone();
    }
    let mut schema = (**schema).clone();
    if let Some(Value::Object(properties)) = schema.get_mut("properties") {
        properties.remove(argument);
        if properties.is_empty() {
            schema.remove("properties");
        }
    }
    if let Some(Value::Array(required)) = schema.get_mut("required") {
        required.retain(|name| name.as_str() != Some(argument));
        if required.is_empty() {
            schema.remove("required");
        }
    }
    let mut tool = tool.clone();
    tool.input_schema = Arc::new(schema);
    tool
}

/// The definition of [`DESCRIBE`].
fn describe_tool() -> Tool {
    serde_json::from_value(json!({
        "name": DESCRIBE,
        "description": "Show in full the description of a tool, or of its parameters, \
            that mcp-hub cut short. Such a description ends with a note naming this tool.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "tool": {"type": "string", "description": "The tool's name, as in the note."}
            },
            "required": ["tool"]
        },
        "annotations": {"readOnlyHint": true}
    }))
    .expect("a valid tool")
}

/// How one server is, for `mcp-hub status`.
pub struct ServerReport {
    pub name: String,
    /// How many tools it has, or why it could not say.
    pub tools: Result<usize, String>,
    /// The MCP version it speaks, once reached.
    pub protocol: Option<String>,
    /// The names of the skills it serves, if the hub passes them on.
    pub skills: Option<Vec<String>>,
    /// Tools it offers that its `tools` in the config leaves out.
    pub unlisted: Vec<String>,
    /// Tools the config names (in `tools` or `fixedArgs`) that it does not offer.
    pub missing: Vec<String>,
    /// For a server that takes credentials: "signedIn" or "signedOut".
    pub sign_in: Option<&'static str>,
}

#[derive(Clone)]
pub struct Hub {
    upstreams: Arc<Vec<Arc<Upstream>>>,
    stats: Stats,
    /// Where results too large to pass on whole are kept for the agent to read.
    results: Arc<PathBuf>,
    /// Tells this hub from one that ran before it, in [`Hub::tools_version`].
    started: u128,
    /// Which server each skill listed is from, by the URI its files start with.
    skills: Arc<std::sync::Mutex<HashMap<String, String>>>,
    /// Whether to serve the hub's own skill, [`crate::skill`].
    own_skill: bool,
}

/// The URIs of skills' files start with this.
const SKILL_SCHEME: &str = "skill://";

/// Most pages of skills asked of one server.
const MAX_SKILL_PAGES: usize = 20;

/// Every skill `upstream` lists, page after page.
async fn skills_of(upstream: &Upstream) -> Result<Vec<Skill>, UpstreamError> {
    upstream
        .ask("skills/list", |peer| async move {
            let (mut skills, mut cursor) = (Vec::new(), None);
            for _ in 0..MAX_SKILL_PAGES {
                let params = cursor.map(|c| PaginatedRequestParams::default().with_cursor(Some(c)));
                let page = peer.list_skills(params).await?;
                skills.extend(page.skills);
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            Ok(skills)
        })
        .await
}

/// Claude Code cuts server instructions longer than this, in characters.
pub const INSTRUCTIONS_LIMIT: usize = 4096;

/// Claude Code shows at most this many skills of one server, and the hub is one server.
pub const SKILLS_LIMIT: usize = 100;

/// The hub's instructions for an agent that gets `servers`: what each one is for.
pub fn instructions_of<'a>(
    servers: impl Iterator<Item = &'a crate::config::ServerConfig>,
) -> String {
    let mut text = format!(
        "Tools from several MCP servers, named \"<server>{SEP}<tool>\". \
         Look for a server's tools when the task matches it:"
    );
    for server in servers {
        text.push_str(&format!("\n- {}", server.name));
        if let Some(d) = &server.description {
            text.push_str(&format!(": {d}"));
        }
    }
    text
}

/// Where a skill's files are: the URI of its `SKILL.md` without that name.
fn skill_root(uri: &str) -> &str {
    uri.rfind('/').map_or(uri, |at| &uri[..=at])
}

/// An error of a server, for the agent: a JSON-RPC error as the server gave it, anything else
/// in the hub's words.
fn rpc_error(server: &str, error: UpstreamError) -> ErrorData {
    match error {
        UpstreamError::Mcp(e) => e,
        e => ErrorData::internal_error(format!("mcp-hub: {server}: {e}"), None),
    }
}

/// How much a tool call returned, for the record: characters of text, and bytes of
/// structured content.
fn sizes(response: &CallToolResponse) -> (usize, usize) {
    let CallToolResponse::Complete(result) = response else {
        return (0, 0);
    };
    let texts = result.content.iter().filter_map(|block| block.as_text());
    let structured = result.structured_content.as_ref();
    (
        texts.map(|text| text.text.chars().count()).sum(),
        structured.map_or(0, |value| value.to_string().len()),
    )
}

/// In a result's `_meta` from MCP 2026-07-28 on: which server answered.
const SERVER_INFO_META: &str = "io.modelcontextprotocol/serverInfo";

/// A result's `_meta` without the server's name and version, which every result of a server
/// of MCP 2026-07-28 carries: the agent knows which server it called, and has no use for them.
fn without_server_info(meta: &mut Option<rmcp::model::MetaObject>) {
    if let Some(object) = meta {
        object.0.remove(SERVER_INFO_META);
        if object.0.is_empty() {
            *meta = None;
        }
    }
}

/// A result of a tool with an output schema that has no structured content: one the hub kept
/// in a file (`maxResult`, here or in a hub further up), or one the server left it out of.
/// MCP clients turn such a success down whole ("has an output schema but did not return
/// structured content", Claude Code), so the agent would never read the note on where the
/// result is. As an error, which needs no structured content, it gets through as it is.
fn unshaped(result: &mut CallToolResult) {
    result.is_error = Some(true);
    result.content.push(ContentBlock::text(
        "[mcp-hub: passed on as an error only because this tool promises structured content \
         and this result has none; the text above is the result.]",
    ));
}

/// Something the hub itself has to tell the agent about a call: a tool error, which the
/// agent reads, rather than a protocol error.
fn note(text: String) -> CallToolResponse {
    CallToolResponse::Complete(CallToolResult::error(vec![ContentBlock::text(text)]))
}

impl Hub {
    pub fn new(upstreams: Vec<Arc<Upstream>>) -> Self {
        Self::with_stats(upstreams, Stats::off())
    }

    /// A hub that records its tool calls in `stats`.
    pub fn with_stats(upstreams: Vec<Arc<Upstream>>, stats: Stats) -> Self {
        Self {
            upstreams: Arc::new(upstreams),
            stats,
            results: Arc::new(crate::stats::state_dir().join("results")),
            started: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
            skills: Arc::default(),
            own_skill: true,
        }
    }

    /// A hub that serves no skill of its own, only its servers'.
    pub fn without_own_skill(mut self) -> Self {
        self.own_skill = false;
        self
    }

    /// Whether this hub serves skills at all: its own, or some of its servers'.
    fn serves_skills(&self) -> bool {
        self.own_skill || self.upstreams.iter().any(|u| u.serves_skills())
    }

    /// The servers whose skills `client` gets.
    fn skill_servers<'a>(&'a self, client: &'a Client) -> impl Iterator<Item = &'a Arc<Upstream>> {
        let upstreams = self.upstreams.iter();
        upstreams.filter(|u| u.serves_skills() && !client.skips(u))
    }

    /// The hub's own skill, then every skill of every server that serves some, for `client`,
    /// in config order. A skill named as one before it is left out: agents tell skills by name.
    async fn list_skills_for(&self, client: &Client) -> Vec<Skill> {
        let asking = self
            .skill_servers(client)
            .map(|u| async move { (u, skills_of(u).await) });
        let mut skills = Vec::new();
        if self.own_skill {
            skills.push(crate::skill::skill());
        }
        for (upstream, listed) in futures::future::join_all(asking).await {
            match listed {
                Ok(listed) => {
                    let mut owners = self.skills.lock().unwrap();
                    for skill in listed {
                        if let Some(first) = skills.iter().find(|s| s.name() == skill.name()) {
                            tracing::warn!(
                                "[{}] skill {} left out: {} has one of that name",
                                upstream.name(),
                                skill.name(),
                                first.uri
                            );
                            continue;
                        }
                        let root = skill_root(&skill.uri).to_owned();
                        owners.insert(root, upstream.name().to_owned());
                        skills.push(skill);
                    }
                }
                Err(e) => tracing::warn!("[{}] skills/list failed: {e}", upstream.name()),
            }
        }
        skills
    }

    /// The server a skill's file at `uri` is from: the one that listed it, or, if `client`
    /// gets the skills of only one server, that one.
    fn skill_owner<'a>(&'a self, client: &'a Client, uri: &str) -> Option<&'a Arc<Upstream>> {
        let listed = {
            let owners = self.skills.lock().unwrap();
            let found = owners
                .iter()
                .filter(|(root, _)| uri.starts_with(root.as_str()));
            found
                .max_by_key(|(root, _)| root.len())
                .map(|(_, server)| server.clone())
        };
        let mut servers = self.skill_servers(client);
        match listed {
            Some(server) => servers.find(|u| u.name() == server),
            None => servers.next().filter(|_| servers.next().is_none()),
        }
    }

    /// Record a request for skills or a skill's files, with what it was `about`: how many
    /// skills were listed and their names' and descriptions' size, or which skill and file.
    fn record_skill(
        &self,
        client: &Client,
        server: &str,
        method: &str,
        started: Instant,
        ok: bool,
        about: Value,
    ) {
        let mut event = json!({
            "server": server,
            "method": method,
            "client": client.name,
            "session": client.session_tag(),
            "ms": started.elapsed().as_millis() as u64,
            "outcome": if ok { "ok" } else { "failed" },
        });
        if let (Some(event), Value::Object(about)) = (event.as_object_mut(), about) {
            event.extend(about);
        }
        self.stats.record("skill", event);
    }

    /// For the record: how many skills a list has, and the characters of their names and
    /// descriptions, which an agent takes in up front.
    fn listed(skills: &[Skill]) -> Value {
        let chars = skills.iter().map(|skill| {
            let front = &skill.frontmatter;
            front.name.chars().count() + front.description.chars().count()
        });
        json!({"skills": skills.len(), "chars": chars.sum::<usize>()})
    }

    /// For the record: the skill a file at `uri` belongs to, and the file's path in it.
    fn file_of(&self, uri: &str) -> Value {
        let root = if uri.starts_with(crate::skill::ROOT) {
            Some(crate::skill::ROOT.to_owned())
        } else {
            let owners = self.skills.lock().unwrap();
            let roots = owners.keys().filter(|root| uri.starts_with(root.as_str()));
            roots.max_by_key(|root| root.len()).cloned()
        };
        let root = root.unwrap_or_else(|| skill_root(uri).to_owned());
        let name = root.trim_end_matches('/').rsplit('/').next().unwrap_or("?");
        json!({"skill": name, "file": &uri[root.len().min(uri.len())..]})
    }

    /// For an agent that leaves out the servers in `skip` and works in `folder`: something
    /// that changes whenever the tools it gets change, and how many servers have yet to say
    /// what tools they have. Leaves out the same servers as [`Hub::tools_for`], so that the
    /// version matches the one its tool list carries.
    pub fn tools_version(&self, skip: &[String], folder: Option<&str>) -> (String, usize) {
        let folder = folder.map(std::path::Path::new);
        let listed = self
            .upstreams
            .iter()
            .filter(|u| !skip.iter().any(|s| s == u.name()) && u.server.serves_folder(folder));
        let (mut changes, mut pending) = (0u64, 0);
        for upstream in listed {
            changes = changes.wrapping_add(upstream.tools_generation());
            pending += usize::from(upstream.pending());
        }
        (self.version(changes), pending)
    }

    /// Ask every server for its tools now, all at once: how many it has, or why it failed,
    /// the MCP version it speaks, and the names of its skills if it serves some (the hub
    /// knows once it has connected). In config order.
    pub async fn status(&self) -> Vec<ServerReport> {
        let asking = self.upstreams.iter().map(|u| async move {
            let listed = u.list_tools().await;
            let skills = match u.serves_skills() {
                true => skills_of(u).await.ok(),
                false => None,
            };
            let (tools, unlisted, missing) = tool_report(&u.server, listed);
            ServerReport {
                name: u.name().to_owned(),
                sign_in: u.sign_in().await,
                tools,
                protocol: u.protocol(),
                skills: skills.map(|s| s.iter().map(|s| s.name().to_owned()).collect()),
                unlisted,
                missing,
            }
        });
        futures::future::join_all(asking).await
    }

    fn version(&self, changes: u64) -> String {
        format!("{:x}-{changes}", self.started)
    }

    /// Keep results too large to pass on whole in `dir` instead of the usual place.
    pub fn keeping_results_in(mut self, dir: PathBuf) -> Self {
        self.results = Arc::new(dir);
        self
    }

    /// What the server's config says to do to a result before passing it on. Returns, for
    /// the record, the size the result had if it was kept in a file, and how many
    /// characters dropping empty fields saved.
    fn shrink(
        &self,
        upstream: &Upstream,
        tool: &str,
        result: &mut CallToolResult,
    ) -> (Option<usize>, usize) {
        let mut saved = 0;
        if upstream.server.compact_results {
            let before = crate::results::size(result);
            crate::results::compact(result);
            saved = before.saturating_sub(crate::results::size(result));
        }
        let Some(max) = upstream.server.max_result else {
            return (None, saved);
        };
        let name = format!("{}-{tool}", upstream.name());
        let name = name.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "_");
        let cut = crate::results::cap(result, max, &self.results, &name);
        (cut, saved)
    }

    pub fn upstreams(&self) -> &[Arc<Upstream>] {
        &self.upstreams
    }

    /// MCP server instructions: what each upstream is for, so clients know when to search its tools.
    pub fn instructions(&self) -> String {
        self.instructions_for(&Client::default())
    }

    fn instructions_for(&self, client: &Client) -> String {
        let upstreams = self.upstreams.iter().filter(|u| !client.skips(u));
        let mut text = instructions_of(upstreams.map(|u| &u.server));
        if client.search {
            text.push_str(&format!(
                "\nThis session finds these tools with {} and calls them with {}.",
                crate::search::SEARCH,
                crate::search::CALL
            ));
        } else {
            let unlisted = self.search_only_for(client);
            if !unlisted.is_empty() {
                text.push_str(&format!(
                    "\nThe tools of {} are not listed: find them with {} and call them with {}.",
                    unlisted.join(", "),
                    crate::search::SEARCH,
                    crate::search::CALL
                ));
            }
        }
        text
    }

    /// The servers `client` gets whose tools are not listed (`searchOnly`), when it has no
    /// tool search of its own for all of them.
    fn search_only_for(&self, client: &Client) -> Vec<&str> {
        let upstreams = self.upstreams.iter().filter(|u| !client.skips(u));
        let search_only = upstreams.filter(|u| u.server.search_only);
        search_only.map(|u| u.name()).collect()
    }

    /// Every upstream's tools, from each one's cached list: see [`Upstream::tools`].
    pub async fn list_tools(&self) -> Vec<Tool> {
        self.tools_for(&Client::default()).await.0
    }

    /// The tools `client` gets, and their version (see [`Hub::tools_version`]). With tool
    /// search, only the hub's own tools and those to load up front (`alwaysLoad`); without
    /// it, every tool but those of `searchOnly` servers, which the hub's two tools reach.
    async fn tools_for(&self, client: &Client) -> (Vec<Tool>, String) {
        let (mut tools, version) = self.every_tool_for(client).await;
        let up_front = |tool: &Tool| {
            let meta = tool.meta.as_ref();
            tool.name == DESCRIBE || meta.is_some_and(|m| m.0.contains_key(ALWAYS_LOAD_META))
        };
        let unlisted: Vec<String> = match client.search {
            true => Vec::new(),
            false => self
                .search_only_for(client)
                .iter()
                .map(|name| format!("{name}{SEP}"))
                .collect(),
        };
        if client.search {
            tools.retain(up_front);
        } else if !unlisted.is_empty() {
            let listed = |tool: &Tool| !unlisted.iter().any(|p| tool.name.starts_with(p.as_str()));
            tools.retain(|tool| up_front(tool) || listed(tool));
        }
        if client.search || !unlisted.is_empty() {
            tools.push(crate::search::search_tool());
            tools.push(crate::search::call_tool());
        }
        (tools, version)
    }

    /// Every tool `client` may call, and their version.
    async fn every_tool_for(&self, client: &Client) -> (Vec<Tool>, String) {
        let upstreams: Vec<_> = self.upstreams.iter().filter(|u| !client.skips(u)).collect();
        let lists = futures::future::join_all(upstreams.iter().map(|u| u.tools_as_of())).await;
        let count = lists.iter().map(|(l, _)| l.as_ref().map_or(0, |l| l.len()));
        let mut tools = Vec::with_capacity(count.sum::<usize>() + 1);
        let mut changes = 0u64;
        for (upstream, (list, generation)) in upstreams.iter().zip(lists) {
            changes = changes.wrapping_add(generation);
            let list = list.iter().flat_map(|list| list.iter());
            let first = tools.len();
            match client.folder_for(upstream) {
                Some((argument, _)) => {
                    tools.extend(list.map(|tool| without_argument(tool, argument)));
                }
                None => tools.extend(list.cloned()),
            }
            let always = &upstream.server.always_load;
            if !always.is_empty() {
                let prefix = format!("{}{SEP}", upstream.name());
                for tool in &mut tools[first..] {
                    let own = tool
                        .name
                        .strip_prefix(prefix.as_str())
                        .unwrap_or(&tool.name);
                    if always.iter().any(|name| name == own) {
                        always_load(tool);
                    }
                }
            }
        }
        let mut listing = self.upstreams.iter().filter(|u| !client.skips(u));
        if listing.any(|u| u.cuts_descriptions()) {
            tools.push(describe_tool());
        }
        (tools, self.version(changes))
    }

    /// Answer a call of [`DESCRIBE`]: what was cut from the tool named in `arguments`.
    async fn describe(
        &self,
        client: &Client,
        arguments: Option<&rmcp::model::JsonObject>,
    ) -> String {
        let asked = arguments
            .and_then(|a| a.get("tool"))
            .and_then(Value::as_str);
        let asked = asked.unwrap_or_default().trim();
        // Agents put a prefix of their own before the hub's names ("mcp__hub__").
        let found = self.upstreams.iter().find_map(|u| {
            let at = asked.find(&format!("{}{SEP}", u.name()))?;
            (at == 0 || asked[..at].ends_with(SEP)).then_some((u, &asked[at..]))
        });
        let Some((upstream, name)) = found.filter(|(u, _)| !client.skips(u)) else {
            return format!(
                "No tool named \"{asked}\". Give the name as in the note, like \"server{SEP}tool\"."
            );
        };
        upstream.tools().await;
        let Some(full) = upstream.full_descriptions(name) else {
            return format!(
                "Nothing was cut from {name}: what its definition says is all there is."
            );
        };
        let mut text = format!("{name}, in full where mcp-hub had cut it.");
        for (parameter, description) in full {
            let title = match parameter.as_str() {
                "" => "Description".to_owned(),
                parameter => format!("Parameter {parameter}"),
            };
            text.push_str(&format!("\n\n## {title}\n\n{description}"));
        }
        text
    }

    /// The agent in `session` is done: stop its copies of the `perAgent` servers.
    pub fn end_session(&self, session: &str) {
        self.stats.activity().session_ended(session_tag(session));
        for upstream in self.upstreams.iter() {
            upstream.end_session(session);
        }
    }

    fn route(&self, name: &str) -> Option<(&Arc<Upstream>, String)> {
        let (server, tool) = name.split_once(SEP)?;
        let upstream = self.upstreams.iter().find(|u| u.name() == server)?;
        Some((upstream, tool.to_owned()))
    }

    /// Whether `upstream`'s tools as the hub lists them have one named `hub_name`.
    async fn lists(&self, upstream: &Upstream, hub_name: &str) -> bool {
        let tools = upstream.tools().await;
        tools.is_some_and(|tools| tools.iter().any(|t| t.name == hub_name))
    }

    /// Whether `hub_name`, as listed, declares an output schema: then its successful results
    /// must carry structured content.
    async fn promises_structure(&self, upstream: &Upstream, hub_name: &str) -> bool {
        let tools = upstream.tools().await;
        tools.is_some_and(|tools| {
            tools
                .iter()
                .any(|t| t.name == hub_name && t.output_schema.is_some())
        })
    }

    /// For a call to `hub_name` the server turned down for its arguments: the arguments the
    /// tool takes, as agents are shown it.
    async fn accepted(&self, upstream: &Upstream, hub_name: &str) -> Option<String> {
        let tools = upstream.tools().await?;
        let tool = tools.iter().find(|t| t.name == hub_name)?;
        accepted_arguments(hub_name, &tool.input_schema)
    }
}

impl ServerHandler for Hub {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::builder().enable_tools().build();
        // A skill's files are resources: the hub serves those of its own skill and its
        // servers' skills.
        if self.serves_skills() {
            capabilities.resources = Some(ResourcesCapability::default());
            let skills = (SKILLS_EXTENSION_ID.to_owned(), JsonObject::new());
            capabilities.extensions = Some([skills].into_iter().collect());
        }
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new("mcp-hub", env!("CARGO_PKG_VERSION")))
            .with_instructions(self.instructions())
    }

    // The two ways a client opens a session; both tell it what the servers are for.
    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, ErrorData> {
        context.peer.set_peer_info(request.clone());
        let mut result = self.negotiate_initialize(&request)?;
        result.instructions = Some(self.instructions_for(&Client::of(&context)));
        Ok(result)
    }

    async fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, ErrorData> {
        let mut info = self.get_info();
        info.instructions = Some(self.instructions_for(&Client::of(&context)));
        let versions = self.supported_protocol_versions().into_owned();
        // Private: what an agent gets depends on the servers it leaves out.
        Ok(DiscoverResult::from_server_info(versions, info)
            .with_ttl_ms(LIST_TTL_MS)
            .with_cache_scope(CacheScope::Private))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let (client, started) = (Client::of(&context), Instant::now());
        let (tools, version) = self.tools_for(&client).await;
        self.stats.activity().seen(client.session_tag());
        self.stats.record(
            "list",
            json!({
                "client": client.name,
                "session": client.session_tag(),
                "skip": client.skipped(),
                "ms": started.elapsed().as_millis() as u64,
                "tools": tools.len(),
                "search": client.search.then_some(true),
            }),
        );
        let mut result = ListToolsResult::with_all_items(tools);
        let (_, pending) = self.tools_version(&client.skip, client.folder.as_deref());
        result.ttl_ms = Some(if pending > 0 { 0 } else { LIST_TTL_MS });
        // Private: what an agent gets depends on its headers.
        result.cache_scope = Some(CacheScope::Private);
        // Exactly the version of this list, for `mcp-hub connect`; the header may be older.
        let meta = serde_json::Map::from_iter([(TOOLS_META.to_owned(), version.into())]);
        result.meta = Some(rmcp::model::MetaObject(meta));
        Ok(result)
    }

    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, ErrorData> {
        let (client, started) = (Client::of(&context), Instant::now());
        let skills = self.list_skills_for(&client).await;
        let about = Self::listed(&skills);
        self.record_skill(&client, "hub", "skills/list", started, true, about);
        let mut result = ListSkillsResult::with_all_items(skills);
        result.ttl_ms = Some(LIST_TTL_MS);
        result.cache_scope = Some(CacheScope::Private);
        Ok(result)
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, ErrorData> {
        let (client, started) = (Client::of(&context), Instant::now());
        let own = crate::skill::skill();
        if self.own_skill && request.uri == own.uri {
            let about = self.file_of(&request.uri);
            self.record_skill(&client, "hub", "skills/get", started, true, about);
            return Ok(GetSkillResult::new(own)
                .with_ttl_ms(LIST_TTL_MS)
                .with_cache_scope(CacheScope::Public));
        }
        let Some(upstream) = self.skill_owner(&client, &request.uri) else {
            let message = format!("No skill at {}", request.uri);
            return Err(ErrorData::invalid_params(message, None));
        };
        let got = upstream
            .ask("skills/get", |peer| {
                let request = request.clone();
                async move { peer.get_skill(request).await }
            })
            .await;
        let (server, about) = (upstream.name(), self.file_of(&request.uri));
        self.record_skill(&client, server, "skills/get", started, got.is_ok(), about);
        got.map_err(|e| rpc_error(upstream.name(), e))
    }

    // The spec has a server of skills list each one's `SKILL.md` among its resources too.
    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let (client, started) = (Client::of(&context), Instant::now());
        let skills = self.list_skills_for(&client).await;
        let about = Self::listed(&skills);
        self.record_skill(&client, "hub", "resources/list", started, true, about);
        let resources = skills.into_iter().map(|skill| {
            let size = match &skill.resources {
                SkillResources::Files(files) => files.iter().find(|f| f.uri == skill.uri),
                _ => None,
            };
            let resource = Resource::new(&skill.uri, &skill.frontmatter.name)
                .with_description(&skill.frontmatter.description)
                .with_mime_type("text/markdown");
            match size {
                Some(file) => resource.with_size(file.size),
                None => resource,
            }
        });
        let mut result = ListResourcesResult::with_all_items(resources.collect());
        result.ttl_ms = Some(LIST_TTL_MS);
        result.cache_scope = Some(CacheScope::Private);
        Ok(result)
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let (client, started) = (Client::of(&context), Instant::now());
        if self.own_skill && request.uri.starts_with(crate::skill::ROOT) {
            let read = crate::skill::read(&request.uri);
            let (ok, about) = (read.is_some(), self.file_of(&request.uri));
            self.record_skill(&client, "hub", "resources/read", started, ok, about);
            let Some(contents) = read else {
                let message = format!("No file at {} in the skill of mcp-hub", request.uri);
                return Err(ErrorData::invalid_params(message, None));
            };
            let result = ReadResourceResult::new(vec![contents])
                .with_ttl_ms(LIST_TTL_MS)
                .with_cache_scope(CacheScope::Public);
            return Ok(result.into());
        }
        let owner = request.uri.starts_with(SKILL_SCHEME);
        let Some(upstream) = owner
            .then(|| self.skill_owner(&client, &request.uri))
            .flatten()
        else {
            let message = format!(
                "No resource at {}: mcp-hub serves only the files of skills",
                request.uri
            );
            return Err(ErrorData::invalid_params(message, None));
        };
        let read = upstream
            .ask("resources/read", |peer| {
                let request = request.clone();
                async move { peer.read_resource_once(request).await }
            })
            .await;
        let (server, about) = (upstream.name(), self.file_of(&request.uri));
        self.record_skill(
            &client,
            server,
            "resources/read",
            started,
            read.is_ok(),
            about,
        );
        read.map_err(|e| rpc_error(upstream.name(), e))
    }

    async fn call_tool(
        &self,
        mut request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let mut via = None;
        if request.name == crate::search::CALL {
            let knows = |name: &str| {
                name == DESCRIBE || name == crate::search::SEARCH || self.route(name).is_some()
            };
            match crate::search::unwrap_call(request.arguments.as_ref(), knows) {
                Ok((name, arguments)) => {
                    request.name = name.into();
                    request.arguments = arguments;
                    via = Some(crate::search::CALL);
                }
                Err(text) => return Ok(note(text)),
            }
        }
        let full_name = request.name.to_string();
        if full_name == DESCRIBE || full_name == crate::search::SEARCH {
            let (client, started) = (Client::of(&context), Instant::now());
            let own = full_name
                .strip_prefix(&format!("hub{SEP}"))
                .unwrap_or(&full_name);
            let activity = self.stats.activity();
            let call = activity.call("hub", own, client.name.as_deref(), client.session_tag());
            let text = if full_name == DESCRIBE {
                self.describe(&client, request.arguments.as_ref()).await
            } else {
                let (tools, _) = self.every_tool_for(&client).await;
                crate::search::search(&tools, request.arguments.as_ref())
            };
            let fields = json!({
                "server": "hub",
                "tool": own,
                "client": client.name,
                "session": client.session_tag(),
                "skip": client.skipped(),
                "ms": started.elapsed().as_millis() as u64,
                "outcome": "ok",
                "text": text.chars().count(),
            });
            call.end(&fields, false);
            self.stats.record("call", fields);
            let result = CallToolResult::success(vec![ContentBlock::text(text)]);
            return Ok(CallToolResponse::Complete(result));
        }
        let Some((upstream, tool)) = self.route(&full_name) else {
            if via.is_some() {
                let text = format!(
                    "mcp-hub: no tool is named \"{full_name}\": find one with {}.",
                    crate::search::SEARCH
                );
                return Ok(note(text));
            }
            return Err(ErrorData::invalid_params(
                format!("Unknown tool: {full_name}"),
                None,
            ));
        };
        let (client, started) = (Client::of(&context), Instant::now());
        let (name, session) = (client.name.as_deref(), client.session_tag());
        let call = self
            .stats
            .activity()
            .call(upstream.name(), &tool, name, session);
        let cancel = context.ct.clone();
        let (mut cut, mut compacted, mut folded) = (None, 0, false);
        let answering = request.input_responses.is_some() || request.request_state.is_some();
        let (outcome, error, response) = if client.skips(upstream) {
            let var = upstream.server.skip_when_env.as_deref();
            let why = match var {
                _ if client.outside(upstream) => match &client.folder {
                    Some(folder) => format!(" in {folder}, by the hub's config"),
                    None => " for agents that do not say which folder they work in".into(),
                },
                Some(var) => format!(" ({var} is set)"),
                None => String::new(),
            };
            let text = format!(
                "mcp-hub: {} is left out of this session{why}. \
                 Use the tools this session has of its own for it.",
                upstream.name()
            );
            ("skipped", None, Ok(note(text)))
        } else if upstream.server.read_only && !self.lists(upstream, &full_name).await {
            let text = format!(
                "mcp-hub: {} is read-only here, and \"{tool}\" is not a tool it marks \
                 read-only (or the hub could not get its tools to check).",
                upstream.name()
            );
            ("refused", None, Ok(note(text)))
        } else if !upstream.server.allows(&tool) {
            // Even if the agent guessed the name of a tool it was never shown.
            let text = format!(
                "mcp-hub: {} has no tool \"{tool}\" here: only the tools the hub's config \
                 lists for it can be called.",
                upstream.name()
            );
            ("refused", None, Ok(note(text)))
        } else {
            request.name = tool.clone().into();
            fix_arguments(&upstream.server, &tool, &mut request.arguments);
            // Where the agent works, unless it named a folder itself (it was not listed).
            if let Some((argument, folder)) = client.folder_for(upstream) {
                let arguments = request.arguments.get_or_insert_default();
                let given = arguments.get(argument);
                if given.is_none_or(|v| v.is_null() || v.as_str() == Some("")) {
                    arguments.insert(argument.to_owned(), folder.into());
                    folded = true;
                }
            }
            let caller = Caller {
                session: client.session.as_deref(),
                asks: client.asks.as_ref(),
            };
            match upstream.call_tool_for(request, caller, context.ct).await {
                Ok(CallToolResponse::Complete(mut result)) => {
                    without_server_info(&mut result.meta);
                    if result.is_error == Some(true)
                        && bad_arguments(&result)
                        && let Some(hint) = self.accepted(upstream, &full_name).await
                    {
                        result.content.push(ContentBlock::text(hint));
                    }
                    (cut, compacted) = self.shrink(upstream, &tool, &mut result);
                    let outcome = match result.is_error {
                        Some(true) => "tool_error",
                        _ => "ok",
                    };
                    // Called by its own name, the tool's output schema is the agent's to check.
                    if via.is_none()
                        && result.structured_content.is_none()
                        && result.is_error != Some(true)
                        && self.promises_structure(upstream, &full_name).await
                    {
                        unshaped(&mut result);
                    }
                    (outcome, None, Ok(CallToolResponse::Complete(result)))
                }
                Ok(CallToolResponse::InputRequired(_)) if client.asks.is_none() => {
                    let text = format!(
                        "mcp-hub: {} needs input from the user for this, and this agent \
                         cannot be asked through mcp-hub: that takes MCP 2026-07-28.",
                        upstream.name()
                    );
                    ("cannot_ask", None, Ok(note(text)))
                }
                Ok(CallToolResponse::InputRequired(mut asked)) => {
                    without_server_info(&mut asked.meta);
                    (
                        "input_required",
                        None,
                        Ok(CallToolResponse::InputRequired(asked)),
                    )
                }
                Ok(response) => ("ok", None, Ok(response)),
                // Its message may repeat what was asked: only the code is recorded.
                Err(UpstreamError::Mcp(mut e)) => {
                    let code = format!("code {}", e.code.0);
                    if e.code == rmcp::model::ErrorCode::INVALID_PARAMS
                        && let Some(hint) = self.accepted(upstream, &full_name).await
                    {
                        e.message = format!("{}\n\n{hint}", e.message).into();
                    }
                    ("rpc_error", Some(code), Err(e))
                }
                Err(e @ UpstreamError::NeedsLogin(_)) => {
                    tracing::warn!("[{}] tools/call {full_name}: {e}", upstream.name());
                    let text = format!("mcp-hub: {e}");
                    ("signed_out", Some(e.to_string()), Ok(note(text)))
                }
                Err(e) => {
                    tracing::warn!("[{}] tools/call {full_name} failed: {e}", upstream.name());
                    let text = format!("mcp-hub: {e}");
                    ("failed", Some(e.to_string()), Ok(note(text)))
                }
            }
        };
        let (text, structured) = response.as_ref().map_or((0, 0), sizes);
        let fields = json!({
                "server": upstream.name(),
                "tool": tool,
                "client": client.name,
                "session": client.session_tag(),
                "skip": client.skipped(),
                "ms": started.elapsed().as_millis() as u64,
                "outcome": outcome,
                "error": error.map(|e| e.chars().take(160).collect::<String>()),
                "text": text,
                "structured": structured,
                "cut": cut,
                "compacted": (compacted > 0).then_some(compacted),
                "folder": folded.then_some(true),
                "via": via,
                "answering": answering.then_some(true),
        });
        call.end(&fields, cancel.is_cancelled());
        self.stats.record("call", fields);
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_in_headers() {
        let path = "/home/me/My Projects/café 100%";
        let encoded = encode_folder(path.as_bytes());
        assert_eq!(encoded, "/home/me/My%20Projects/caf%C3%A9%20100%25");
        let mut headers = hyper::HeaderMap::new();
        let mut with = |value: &str| {
            headers.insert(FOLDER_HEADER, value.parse().unwrap());
            folder(&headers)
        };
        assert_eq!(with(&encoded).as_deref(), Some(path));
        assert_eq!(with("relative/path"), None);
        assert_eq!(with("/bad%2"), None);
        assert_eq!(with("/not%FFutf8"), None);
        assert_eq!(with("/nul%00"), None);
    }

    #[test]
    fn tool_names() {
        assert!(usable_tool_name("sentry__search_issues"));
        assert!(!usable_tool_name("x__bad.name"));
        assert!(!usable_tool_name(&"a".repeat(65)));
    }

    #[test]
    fn cuts_long_descriptions() {
        assert_eq!(cut(&"word ".repeat(40), 200, "s__t"), None);
        // Only just too long: the note would take the room that cutting saves.
        assert_eq!(cut(&"word ".repeat(43), 200, "s__t"), None);

        let text = format!(
            "{}\n\n{}",
            "first ".repeat(25).trim(),
            "second ".repeat(100)
        );
        let short = cut(&text, 200, "s__t").unwrap();
        let (head, note) = short.split_once("\n\n[").unwrap();
        assert_eq!(head, "first ".repeat(25).trim());
        assert!(
            note.contains(r#"call hub__describe with {"tool": "s__t"}"#),
            "{note}"
        );
        assert!(
            note.contains(&format!("{} more characters", text.len() - head.len())),
            "{note}"
        );

        // No paragraph or line to end at, and characters of several bytes.
        let short = cut(&"é".repeat(1000), 200, "s__t").unwrap();
        assert!(short.starts_with(&"é".repeat(200)) && !short.starts_with(&"é".repeat(201)));
    }

    #[test]
    fn cuts_tool_and_parameter_descriptions() {
        let long = "x ".repeat(400);
        let tool: Tool = serde_json::from_value(json!({
            "name": "t",
            "description": long,
            "inputSchema": {"type": "object", "properties": {
                "command": {"type": "string", "description": long},
                "description": {"type": "string", "description": "short"},
                "nested": {"type": "object", "properties": {"deep": {"description": long}}},
            }},
        }))
        .unwrap();
        let plain: Tool =
            serde_json::from_value(json!({"name": "p", "inputSchema": {"type": "object"}}))
                .unwrap();
        let all = [tool.clone(), plain.clone()];

        let server = |max: &str| {
            let config =
                format!(r#"{{"servers":{{"s":{{"url":"https://s/","maxDescription":{max}}}}}}}"#);
            crate::config::parse_config(&config)
                .unwrap()
                .servers
                .remove(0)
        };
        let listed = hub_tools(&server("200"), &all).unwrap();
        let parts: Vec<_> = listed.full["s__t"]
            .iter()
            .map(|(p, _)| p.as_str())
            .collect();
        assert_eq!(parts, ["", "command", "nested.deep"]);
        assert!(listed.full["s__t"].iter().all(|(_, text)| *text == long));
        let cut_tool = &listed.tools[0];
        assert!(cut_tool.description.as_ref().unwrap().len() < 400);
        let schema = Value::Object((*cut_tool.input_schema).clone());
        assert!(
            schema["properties"]["command"]["description"]
                .as_str()
                .unwrap()
                .len()
                < 400
        );
        assert_eq!(schema["properties"]["description"]["description"], "short");
        // A tool with nothing to cut is passed on as it came.
        assert!(!listed.full.contains_key("s__p"));
        assert!(Arc::ptr_eq(
            &listed.tools[1].input_schema,
            &plain.input_schema
        ));

        let listed = hub_tools(&server("0"), &all).unwrap();
        assert!(listed.full.is_empty());
        assert_eq!(listed.tools[0].description, tool.description);
    }
}
