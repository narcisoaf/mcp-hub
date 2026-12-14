//! `mcp-hub import`: the MCP servers set up in each agent's own config, as entries for the
//! hub's. Shown first; written with `--write`. Literal secrets never go in the hub's config:
//! they go in its secret store, as `secretEnv` or `bearer`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use crate::config::{Config, Endpoint, config_path, parse_config};
use crate::oauth::secret_env_key;
use crate::secrets::SecretStore;

/// A server as an agent's config has it.
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
        /// The agent said "sse", the transport before streamable HTTP.
        sse: bool,
    },
}

/// One server found in an agent's config.
#[derive(Debug, Clone)]
pub struct Found {
    pub agent: &'static str,
    pub file: PathBuf,
    pub name: String,
    pub entry: Entry,
    /// For a server set up for one project only: its folder.
    pub folder: Option<String>,
}

/// The configs of the agents the hub knows, where they are on this machine.
pub fn sources(home: &Path) -> Vec<(&'static str, PathBuf)> {
    let mac = cfg!(target_os = "macos");
    let app_support = |rest: &str| home.join("Library/Application Support").join(rest);
    let xdg = |rest: &str| home.join(".config").join(rest);
    vec![
        ("Claude Code", home.join(".claude.json")),
        (
            "Claude Desktop",
            if mac {
                app_support("Claude/claude_desktop_config.json")
            } else {
                xdg("Claude/claude_desktop_config.json")
            },
        ),
        ("Cursor", home.join(".cursor/mcp.json")),
        ("Windsurf", home.join(".codeium/windsurf/mcp_config.json")),
        ("Gemini CLI", home.join(".gemini/settings.json")),
        (
            "VS Code",
            if mac {
                app_support("Code/User/mcp.json")
            } else {
                xdg("Code/User/mcp.json")
            },
        ),
        ("Codex", home.join(".codex/config.toml")),
    ]
}

fn strings(value: Option<&Value>) -> Vec<String> {
    let items = value.and_then(Value::as_array).into_iter().flatten();
    items
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}

fn string_map(value: Option<&Value>) -> BTreeMap<String, String> {
    let members = value.and_then(Value::as_object).into_iter().flatten();
    let text = |v: &Value| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(_) | Value::Bool(_) => Some(v.to_string()),
        _ => None,
    };
    members
        .filter_map(|(k, v)| Some((k.clone(), text(v)?)))
        .collect()
}

/// One server's entry in the JSON most agents use, or `None` if it has neither a command nor
/// a URL (or is turned off).
fn json_entry(value: &Value) -> Option<Entry> {
    let object = value.as_object()?;
    if object.get("disabled").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let kind = object.get("type").and_then(Value::as_str);
    if let Some(command) = object.get("command").and_then(Value::as_str) {
        return Some(Entry::Stdio {
            command: command.to_owned(),
            args: strings(object.get("args")),
            env: string_map(object.get("env")),
            cwd: object.get("cwd").and_then(Value::as_str).map(str::to_owned),
        });
    }
    // Windsurf says serverUrl, Gemini httpUrl.
    let url = ["url", "serverUrl", "httpUrl"]
        .iter()
        .find_map(|key| object.get(*key).and_then(Value::as_str))?;
    Some(Entry::Http {
        url: url.to_owned(),
        headers: string_map(object.get("headers")),
        sse: kind == Some("sse")
            || (object.contains_key("url") && kind.is_none() && url.ends_with("/sse")),
    })
}

fn servers_in(
    object: Option<&Value>,
    agent: &'static str,
    file: &Path,
    folder: Option<&str>,
) -> Vec<Found> {
    let members = object.and_then(Value::as_object).into_iter().flatten();
    members
        .filter_map(|(name, value)| {
            Some(Found {
                agent,
                file: file.to_owned(),
                name: name.clone(),
                entry: json_entry(value)?,
                folder: folder.map(str::to_owned),
            })
        })
        .collect()
}

/// The servers in an agent's JSON config: under `mcpServers` (VS Code: `servers`), and for
/// Claude Code also each project's.
pub fn parse_json(agent: &'static str, file: &Path, text: &str) -> Result<Vec<Found>> {
    let config: Value = serde_json::from_str(text).context("not JSON")?;
    let key = if agent == "VS Code" {
        "servers"
    } else {
        "mcpServers"
    };
    let mut found = servers_in(config.get(key), agent, file, None);
    if agent == "Claude Code" {
        let projects = config.get("projects").and_then(Value::as_object);
        for (folder, project) in projects.into_iter().flatten() {
            found.extend(servers_in(
                project.get("mcpServers"),
                agent,
                file,
                Some(folder),
            ));
        }
    }
    Ok(found)
}

/// The servers in Codex's `config.toml`, under `[mcp_servers.<name>]`.
pub fn parse_codex(file: &Path, text: &str) -> Result<Vec<Found>> {
    let config: toml::Table = toml::from_str(text).context("not TOML")?;
    let config = serde_json::to_value(config)?;
    let members = config.get("mcp_servers").and_then(Value::as_object);
    let mut found = Vec::new();
    for (name, server) in members.into_iter().flatten() {
        if server.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let entry = if let Some(command) = server.get("command").and_then(Value::as_str) {
            Entry::Stdio {
                command: command.to_owned(),
                args: strings(server.get("args")),
                env: string_map(server.get("env")),
                cwd: server.get("cwd").and_then(Value::as_str).map(str::to_owned),
            }
        } else if let Some(url) = server.get("url").and_then(Value::as_str) {
            let mut headers = string_map(server.get("http_headers"));
            // Headers whose values are in the agent's environment.
            for (header, var) in string_map(server.get("env_http_headers")) {
                headers.insert(header, format!("${{{var}}}"));
            }
            if let Some(var) = server.get("bearer_token_env_var").and_then(Value::as_str) {
                headers.insert("Authorization".into(), format!("Bearer ${{{var}}}"));
            }
            Entry::Http {
                url: url.to_owned(),
                headers,
                sse: false,
            }
        } else {
            continue;
        };
        found.push(Found {
            agent: "Codex",
            file: file.to_owned(),
            name: name.clone(),
            entry,
            folder: None,
        });
    }
    Ok(found)
}

/// Every server in the agents' configs under `home`, and the files that could not be read.
pub fn find(home: &Path) -> (Vec<Found>, Vec<String>) {
    let (mut found, mut problems) = (Vec::new(), Vec::new());
    for (agent, file) in sources(home) {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let parsed = match agent {
            "Codex" => parse_codex(&file, &text),
            _ => parse_json(agent, &file, &text),
        };
        match parsed {
            Ok(servers) => found.extend(servers),
            Err(e) => problems.push(format!("{}: {e:#}", file.display())),
        }
    }
    (found, problems)
}

/// A name the hub takes for a server called `name`: lowercase letters, digits and dashes,
/// 24 at most, not "hub".
pub fn server_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let mut out: String = out.trim_end_matches('-').chars().take(24).collect();
    while out.ends_with('-') {
        out.pop();
    }
    match out.as_str() {
        "" => "server".into(),
        "hub" => "hub-server".into(),
        _ => out,
    }
}

/// Whether an environment variable or header named `name` holds a secret, by its name.
fn secret_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase().replace('-', "_");
    let words = [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "API_KEY",
        "APIKEY",
        "ACCESS_KEY",
        "PRIVATE",
        "CREDENTIAL",
        "COOKIE",
        "AUTH",
        "SESSION",
    ];
    words.iter().any(|w| name.contains(w))
        || name.ends_with("_KEY")
        || name == "KEY"
        || name.ends_with("_PAT")
        || name == "PAT"
}

/// Whether `value` looks like a secret whatever it is called: a known token prefix, or a long
/// run of letters and digits.
fn secret_value(value: &str) -> bool {
    let prefixes = [
        "sk-",
        "sk_",
        "pk_",
        "rk_",
        "ghp_",
        "gho_",
        "ghs_",
        "ghu_",
        "github_pat_",
        "glpat-",
        "xox",
        "AKIA",
        "eyJ",
        "ya29.",
        "phc_",
        "phx_",
        "sntrys_",
        "sntryu_",
        "lin_api_",
        "ntn_",
        "secret_",
    ];
    if prefixes.iter().any(|p| value.starts_with(p)) {
        return true;
    }
    if let Ok(url) = url::Url::parse(value)
        && url.password().is_some()
    {
        return true;
    }
    value.len() >= 24
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'=' | b'+'))
        && value.bytes().any(|b| b.is_ascii_digit())
        && value.bytes().any(|b| b.is_ascii_alphabetic())
}

/// Whether `value` names something in an environment the hub cannot see: VS Code's
/// `${input:...}`, `${env:...}` and the like.
fn agent_variable(value: &str) -> bool {
    value.contains("${") && crate::expand::check(value).is_err()
}

/// What `mcp-hub import` proposes.
#[derive(Debug, Default)]
pub struct Proposal {
    /// Entries for the hub's `servers`, by name, with where each was found.
    pub servers: Vec<(String, Value, String)>,
    /// Secrets to keep in the hub's store, by key, for the server they are of.
    pub secrets: Vec<(String, String, String)>,
    /// What the owner has to do or know, by server.
    pub notes: Vec<(String, String)>,
    /// Servers not proposed, and why.
    pub skipped: Vec<(String, String)>,
}

/// Whether `entry` is the hub itself, as agents are set up to reach it.
fn is_hub(entry: &Entry, port: u16) -> bool {
    match entry {
        Entry::Stdio { command, .. } => {
            Path::new(command).file_name().and_then(|n| n.to_str()) == Some("mcp-hub")
        }
        Entry::Http { url, .. } => url::Url::parse(url).is_ok_and(|url| {
            matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
                && url.port() == Some(port)
        }),
    }
}

/// Whether the hub already has a server like `entry`: the same command and arguments, or
/// the same URL.
fn already(config: &Config, entry: &Entry) -> Option<String> {
    config.servers.iter().find_map(|server| {
        let same = match (&server.endpoint, entry) {
            (Endpoint::Stdio(stdio), Entry::Stdio { command, args, .. }) => {
                stdio.command == *command && stdio.args == *args
            }
            (Endpoint::Http(url), Entry::Http { url: other, .. }) => {
                url.as_str().trim_end_matches('/') == other.trim_end_matches('/')
            }
            _ => false,
        };
        same.then(|| server.name.clone())
    })
}

/// What to add to the hub's config for the servers `found`, leaving out the hub itself, those
/// it already has, and any not in `only` if that names some.
pub fn propose(found: &[Found], config: &Config, only: &[String]) -> Proposal {
    let mut proposal = Proposal::default();
    let mut seen: Vec<(String, Entry)> = Vec::new();
    for found in found {
        let name = server_name(&found.name);
        let from = format!("{} ({})", found.agent, found.file.display());
        if !only.is_empty() && !only.iter().any(|o| *o == name || *o == found.name) {
            continue;
        }
        if is_hub(&found.entry, config.port) {
            continue;
        }
        if let Some(had) = already(config, &found.entry) {
            let why = format!("the hub has it already, as \"{had}\"");
            proposal.skipped.push((format!("{name} in {from}"), why));
            continue;
        }
        if let Some((_, entry)) = seen.iter().find(|(n, _)| *n == name) {
            if *entry != found.entry {
                let why = "another agent sets up a server of that name differently".to_owned();
                proposal.skipped.push((format!("{name} in {from}"), why));
            } else if let Some((_, Value::Object(server), _)) =
                proposal.servers.iter_mut().find(|(n, _, _)| *n == name)
            {
                // The same server once more: for one more project, or for every folder.
                match &found.folder {
                    None => {
                        server.remove("onlyInFolders");
                    }
                    Some(folder) => {
                        if let Some(Value::Array(folders)) = server.get_mut("onlyInFolders")
                            && !folders.iter().any(|f| f == folder)
                        {
                            folders.push(folder.clone().into());
                        }
                    }
                }
            }
            continue;
        }
        if config.servers.iter().any(|s| s.name == name) {
            let why = format!("the hub has a server named \"{name}\" already");
            proposal.skipped.push((format!("{name} in {from}"), why));
            continue;
        }
        seen.push((name.clone(), found.entry.clone()));
        let mut server = Map::new();
        let note = |proposal: &mut Proposal, text: String| {
            proposal.notes.push((name.clone(), text));
        };
        match &found.entry {
            Entry::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                server.insert("command".into(), command.clone().into());
                if !args.is_empty() {
                    server.insert("args".into(), json!(args));
                }
                let named = std::iter::once(command)
                    .chain(args)
                    .chain(cwd)
                    .any(|v| v.contains("${"));
                if named {
                    note(
                        &mut proposal,
                        "its command, args or cwd take ${...} variables, which the hub fills in only in env and headers: write their values in yourself".into(),
                    );
                }
                let (mut plain, mut secret_env) = (Map::new(), Vec::new());
                for (var, value) in env {
                    if agent_variable(value) {
                        note(
                            &mut proposal,
                            format!(
                                "env.{var} is \"{value}\", which only the agent can fill in: set it in the hub's config yourself"
                            ),
                        );
                    } else if value.contains("${") {
                        plain.insert(var.clone(), value.clone().into());
                        note(
                            &mut proposal,
                            format!(
                                "env.{var} takes {value} from the hub's environment: set it where the hub runs"
                            ),
                        );
                    } else if (secret_name(var) || secret_value(value))
                        && !crate::config::valid_secret_env_name(var)
                    {
                        note(
                            &mut proposal,
                            format!(
                                "env.{var} holds a secret, and the hub keeps secrets only for variables named with A-Z, a-z, 0-9 and _: set it up yourself"
                            ),
                        );
                    } else if secret_name(var) || secret_value(value) {
                        secret_env.push(var.clone());
                        proposal.secrets.push((
                            secret_env_key(&name, var),
                            value.clone(),
                            name.clone(),
                        ));
                    } else {
                        plain.insert(var.clone(), value.clone().into());
                    }
                }
                if !plain.is_empty() {
                    server.insert("env".into(), Value::Object(plain));
                }
                if !secret_env.is_empty() {
                    server.insert("secretEnv".into(), json!(secret_env));
                }
                if let Some(cwd) = cwd {
                    server.insert("cwd".into(), cwd.clone().into());
                }
            }
            Entry::Http { url, headers, sse } => {
                server.insert("url".into(), url.clone().into());
                if url.contains("${") {
                    note(
                        &mut proposal,
                        "its url takes ${...} variables, which the hub fills in only in env and headers: write their values in yourself".into(),
                    );
                }
                let mut kept = Map::new();
                for (header, value) in headers {
                    let bearer = value.strip_prefix("Bearer ").map(str::trim);
                    let lower = header.to_ascii_lowercase();
                    if crate::config::RESERVED_HEADERS.contains(&lower.as_str()) {
                        note(
                            &mut proposal,
                            format!("headers.{header} is left out: the hub sets it itself"),
                        );
                    } else if header.parse::<hyper::http::HeaderName>().is_err()
                        || value.contains(['\r', '\n'])
                    {
                        note(
                            &mut proposal,
                            format!(
                                "headers.{header} is left out: it is not a header the hub can send"
                            ),
                        );
                    } else if agent_variable(value) {
                        note(
                            &mut proposal,
                            format!(
                                "headers.{header} is \"{value}\", which only the agent can fill in: set it in the hub's config yourself"
                            ),
                        );
                    } else if value.contains("${") {
                        kept.insert(header.clone(), value.clone().into());
                        note(
                            &mut proposal,
                            format!(
                                "headers.{header} takes a variable from the hub's environment: set it where the hub runs"
                            ),
                        );
                    } else if header.eq_ignore_ascii_case("authorization")
                        && let Some(token) = bearer.filter(|t| !t.is_empty())
                    {
                        server.insert("bearer".into(), true.into());
                        proposal.secrets.push((
                            format!("{name}:bearer"),
                            token.to_owned(),
                            name.clone(),
                        ));
                    } else if secret_name(header) || secret_value(value) {
                        let var = format!("{}_{}", name, header)
                            .to_ascii_uppercase()
                            .replace(|c: char| !c.is_ascii_alphanumeric(), "_");
                        kept.insert(header.clone(), format!("${{{var}}}").into());
                        note(
                            &mut proposal,
                            format!(
                                "headers.{header} held a secret, left out of the hub's config: set {var} where the hub runs"
                            ),
                        );
                    } else {
                        kept.insert(header.clone(), value.clone().into());
                    }
                }
                if !kept.is_empty() {
                    server.insert("headers".into(), Value::Object(kept));
                }
                if *sse {
                    note(
                        &mut proposal,
                        "the agent reaches it over SSE; the hub speaks streamable HTTP, which most such servers also serve, at another path at times".into(),
                    );
                }
                if headers.is_empty() && !*sse {
                    note(
                        &mut proposal,
                        format!(
                            "if it asks to sign in, add \"oauth\": {{}} and run \"mcp-hub login {name}\""
                        ),
                    );
                }
            }
        }
        if let Some(folder) = &found.folder {
            server.insert("onlyInFolders".into(), json!([folder]));
        }
        proposal
            .servers
            .push((name.clone(), Value::Object(server), from));
    }
    proposal
}

/// `mcp-hub import [--write] [server ...]`.
pub async fn import(store: &SecretStore, args: &[String]) -> Result<()> {
    let p = crate::ui::out();
    let write = args.iter().any(|a| a == "--write");
    let only: Vec<String> = args
        .iter()
        .filter(|a| !a.starts_with("--"))
        .cloned()
        .collect();
    if let Some(flag) = args.iter().find(|a| a.starts_with("--") && *a != "--write") {
        bail!("unknown option {flag}: usage: mcp-hub import [--write] [server ...]");
    }
    let path = config_path();
    let text = std::fs::read_to_string(&path).unwrap_or_else(|_| "{}".into());
    let config =
        parse_config(&text).with_context(|| format!("invalid config {}", path.display()))?;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let (found, problems) = find(&home);
    for problem in &problems {
        println!("{}", p.yellow(format!("Could not read {problem}")));
    }
    let proposal = propose(&found, &config, &only);
    for (what, why) in &proposal.skipped {
        println!("Skipped {what}: {why}.");
    }
    if proposal.servers.is_empty() {
        println!("Nothing to import: the agents' configs have no servers the hub lacks.");
        return Ok(());
    }
    let mut servers = Map::new();
    for (name, server, _) in &proposal.servers {
        servers.insert(name.clone(), server.clone());
    }
    println!(
        "\n{}\n",
        serde_json::to_string_pretty(&json!({ "servers": servers }))?
    );
    for (name, _, from) in &proposal.servers {
        let secrets = proposal
            .secrets
            .iter()
            .filter(|(_, _, of)| of == name)
            .count();
        let kept = match secrets {
            0 => String::new(),
            n => format!(", {n} secret(s) for the hub's store"),
        };
        println!("{}: from {from}{kept}", p.bold(name));
        for (_, note) in proposal.notes.iter().filter(|(of, _)| of == name) {
            println!("  - {note}");
        }
    }
    if !write {
        println!(
            "\nNothing was changed. To add these to {}, run \"mcp-hub import --write\" (or name the servers to add only those).",
            path.display()
        );
        return Ok(());
    }

    // The config as it is, with the new servers at the end.
    let mut raw: Value = serde_json::from_str(&text).context("reading the config as JSON")?;
    let object = raw
        .as_object_mut()
        .context("the config is not a JSON object")?;
    let entries = object
        .entry("servers")
        .or_insert_with(|| Value::Object(Map::new()));
    let entries = entries
        .as_object_mut()
        .context("\"servers\" is not an object")?;
    for (name, server) in servers {
        entries.insert(name, server);
    }
    let new_text = format!("{}\n", serde_json::to_string_pretty(&raw)?);
    parse_config(&new_text).context("the config with the new servers would not be valid")?;
    for (key, value, _) in &proposal.secrets {
        store
            .set(key, value)
            .await
            .with_context(|| format!("storing a secret as {key}"))?;
    }
    if path.exists() {
        let backup = path.with_extension("json.bak");
        std::fs::copy(&path, &backup)
            .with_context(|| format!("keeping a copy as {}", backup.display()))?;
        println!("\nThe config as it was is in {}.", backup.display());
    } else if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, new_text).with_context(|| format!("writing {}", path.display()))?;
    println!(
        "{}Added {} server(s) to {}{}.",
        p.ok(""),
        proposal.servers.len(),
        path.display(),
        match proposal.secrets.len() {
            0 => String::new(),
            n => format!(", and {n} secret(s) to the hub's secret store"),
        }
    );
    println!(
        "Restart the hub to start them, then take them out of each agent's config above: the agents get them from the hub now."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file() -> PathBuf {
        PathBuf::from("/x/config")
    }

    #[test]
    fn reads_the_agents_configs() {
        let claude = r#"{"mcpServers": {
            "hub": {"type": "stdio", "command": "/home/u/.cargo/bin/mcp-hub", "args": ["connect"]},
            "GitHub_Server": {"type": "http", "url": "https://api.example/mcp",
                "headers": {"Authorization": "Bearer ghp_abcdefghijklmnop1234"}}
          },
          "projects": {"/home/u/web": {"mcpServers": {
            "chrome-devtools": {"command": "npx", "args": ["chrome-devtools-mcp@latest"],
                "env": {"DEBUG": "1", "SENTRY_TOKEN": "abc"}}}}}}"#;
        let found = parse_json("Claude Code", &file(), claude).unwrap();
        assert_eq!(found.len(), 3);
        assert_eq!(found[2].folder.as_deref(), Some("/home/u/web"));

        let codex = r#"
            [mcp_servers.linear]
            url = "https://mcp.linear.app/mcp"
            bearer_token_env_var = "LINEAR_TOKEN"
            [mcp_servers.off]
            command = "x"
            enabled = false
            [mcp_servers.fs]
            command = "npx"
            args = ["-y", "fs-mcp"]
            env = { ROOT = "/data" }
        "#;
        let found = parse_codex(&file(), codex).unwrap();
        let names: Vec<_> = found.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["linear", "fs"]);
        let Entry::Http { headers, .. } = &found[0].entry else {
            panic!()
        };
        assert_eq!(headers["Authorization"], "Bearer ${LINEAR_TOKEN}");

        let vscode = r#"{"servers": {"gh": {"type": "sse", "url": "https://a.example/sse",
            "headers": {"X-Key": "${input:key}"}}}}"#;
        let found = parse_json("VS Code", &file(), vscode).unwrap();
        assert!(matches!(&found[0].entry, Entry::Http { sse: true, .. }));
        assert!(parse_json("Cursor", &file(), "not json").is_err());
    }

    #[test]
    fn keeps_secrets_out_of_the_config() {
        let config = parse_config(
            r#"{"servers": {"sentry": {"url": "https://mcp.sentry.dev/mcp", "oauth": {}}}}"#,
        )
        .unwrap();
        let claude = r#"{"mcpServers": {
            "hub": {"command": "mcp-hub", "args": ["connect"]},
            "Sentry": {"url": "https://mcp.sentry.dev/mcp/"},
            "GitHub_Server": {"type": "http", "url": "https://api.example/mcp",
                "headers": {"Authorization": "Bearer ghp_abcdefghijklmnop1234", "X-Org": "acme",
                    "X-Api-Key": "k1"}},
            "vsc": {"url": "https://v.example/mcp", "headers": {"X-Key": "${input:key}"}}
          },
          "projects": {"/home/u/web": {"mcpServers": {
            "db": {"command": "npx", "args": ["db-mcp"],
                "env": {"DEBUG": "1", "DB_PASSWORD": "hunter2", "URL": "postgres://u:pw@h/db",
                    "HOME_DIR": "${HOME}"}}}}}}"#;
        let found = parse_json("Claude Code", &file(), claude).unwrap();
        let proposal = propose(&found, &config, &[]);
        let names: Vec<_> = proposal
            .servers
            .iter()
            .map(|(n, _, _)| n.as_str())
            .collect();
        assert_eq!(names, ["github-server", "vsc", "db"]);
        assert!(
            proposal.skipped[0].1.contains("as \"sentry\""),
            "{:?}",
            proposal.skipped
        );

        let all = serde_json::to_string(
            &proposal
                .servers
                .iter()
                .map(|(_, s, _)| s)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        for secret in ["ghp_", "hunter2", "pw@", "k1"] {
            assert!(!all.contains(secret), "{secret} in {all}");
        }
        let github = &proposal.servers[0].1;
        assert_eq!(github["bearer"], true);
        assert_eq!(github["headers"]["X-Org"], "acme");
        assert_eq!(github["headers"]["X-Api-Key"], "${GITHUB_SERVER_X_API_KEY}");
        let db = &proposal.servers[2].1;
        assert_eq!(db["secretEnv"], json!(["DB_PASSWORD", "URL"]));
        assert_eq!(db["env"], json!({"DEBUG": "1", "HOME_DIR": "${HOME}"}));
        assert_eq!(db["onlyInFolders"], json!(["/home/u/web"]));
        let keys: Vec<_> = proposal
            .secrets
            .iter()
            .map(|(k, _, _)| k.as_str())
            .collect();
        assert_eq!(
            keys,
            ["github-server:bearer", "db:env:db_password", "db:env:url"]
        );
        assert!(
            proposal
                .notes
                .iter()
                .any(|(n, t)| n == "vsc" && t.contains("only the agent"))
        );
        assert!(proposal.servers[1].1.get("headers").is_none());

        // Each proposed entry is one the hub takes.
        let mut text = json!({"servers": {}});
        for (name, server, _) in &proposal.servers {
            text["servers"][name] = server.clone();
        }
        parse_config(&text.to_string()).unwrap();

        let only = propose(&found, &config, &["db".to_owned()]);
        assert_eq!(only.servers.len(), 1);

        // Headers and variables the hub's config does not take are left out, with a note.
        let odd = r#"{"mcpServers": {
            "web": {"url": "https://w.example/mcp", "headers": {"Accept": "application/json",
                "X-Org": "acme"}},
            "tool": {"command": "x", "args": ["--dir", "${HOME}/x"],
                "env": {"my-token": "abcdefghijklmnopqrstuvwx12"}}}}"#;
        let found = parse_json("Cursor", &file(), odd).unwrap();
        let proposal = propose(&found, &config, &[]);
        let mut text = json!({"servers": {}});
        for (name, server, _) in &proposal.servers {
            text["servers"][name] = server.clone();
        }
        parse_config(&text.to_string()).unwrap();
        assert_eq!(text["servers"]["web"]["headers"], json!({"X-Org": "acme"}));
        assert!(proposal.secrets.is_empty());
        assert!(
            proposal
                .notes
                .iter()
                .any(|(n, t)| n == "tool" && t.contains("fills in only"))
        );
    }

    #[test]
    fn merges_the_folders_of_one_server() {
        let config = parse_config("{}").unwrap();
        let entry = r#"{"command": "npx", "args": ["devtools"]}"#;
        let claude = format!(
            r#"{{"projects": {{"/a": {{"mcpServers": {{"dev": {entry}}}}},
                "/b": {{"mcpServers": {{"dev": {entry}}}}}}}}}"#
        );
        let mut found = parse_json("Claude Code", &file(), &claude).unwrap();
        let proposal = propose(&found, &config, &[]);
        assert_eq!(proposal.servers[0].1["onlyInFolders"], json!(["/a", "/b"]));
        // Another agent has it for every folder.
        let cursor = format!(r#"{{"mcpServers": {{"dev": {entry}}}}}"#);
        found.extend(parse_json("Cursor", &file(), &cursor).unwrap());
        let proposal = propose(&found, &config, &[]);
        assert!(proposal.servers[0].1.get("onlyInFolders").is_none());
    }

    #[test]
    fn names_servers_as_the_hub_takes_them() {
        assert_eq!(server_name("GitHub_Server"), "github-server");
        assert_eq!(server_name("hub"), "hub-server");
        assert_eq!(server_name("@scope/thing"), "scope-thing");
        assert_eq!(
            server_name("a-very-long-server-name-indeed-yes"),
            "a-very-long-server-name"
        );
        assert!(secret_value("sk-abc") && secret_value("abcdefghijklmnopqrstuvwx12"));
        assert!(!secret_value("/usr/local/bin") && !secret_value("production"));
    }
}
