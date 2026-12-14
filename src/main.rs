use std::io::{IsTerminal, Read};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use mcp_hub::{
    TOKEN_KEY,
    activity::Activity,
    config::{Auth, Config, Endpoint, config_path, load_config},
    connect, http,
    hub::Hub,
    login::login,
    oauth::{credential_keys, secret_env_key},
    secrets::SecretStore,
    stats::{self, Stats},
    ui::{self, Paint},
    update,
    upstream::{Timings, Upstream},
};
use tokio_util::sync::CancellationToken;

/// The commands, in groups: (heading, [(command, what it does)]).
const COMMANDS: &[(&str, &[(&str, &str)])] = &[
    (
        "The hub",
        &[
            ("serve", "run the proxy on http://127.0.0.1:<port>/mcp"),
            ("status [--json]", "ask every upstream server for its tools"),
            (
                "check [--wait N]",
                "whether the hub answers on its port, waiting up to N seconds",
            ),
            (
                "stats [--days N] [--all] [--json]",
                "what the hub did lately: calls, failures, result and definition sizes",
            ),
        ],
    ),
    (
        "Upstream servers",
        &[
            (
                "login <server>",
                "log in to an OAuth server (opens your browser)",
            ),
            (
                "login <server> --paste",
                "log in from a browser on another device, pasting back where it lands",
            ),
            ("logout <server>", "delete stored credentials for a server"),
            (
                "import [--write] [server ...]",
                "the servers in your agents' own configs, as entries for the hub's",
            ),
            (
                "set-token <server>",
                "store a static bearer token for a \"bearer\" server",
            ),
            (
                "set-token <server> <VAR>",
                "store the value of VAR, one of a command server's \"secretEnv\"",
            ),
        ],
    ),
    (
        "Agents",
        &[
            (
                "connect",
                "for an agent's config: MCP on stdin/stdout, forwarded to the hub",
            ),
            (
                "headers",
                "for an agent's config: the HTTP headers to send to the hub, as JSON",
            ),
            (
                "token",
                "print the hub's bearer token, creating it if needed",
            ),
            (
                "token --rotate",
                "replace the token; the running hub turns the old one down",
            ),
        ],
    ),
    (
        "Updates",
        &[
            (
                "update",
                "update to the latest release (installs made by install.sh)",
            ),
            (
                "update --check",
                "only check whether a newer release exists",
            ),
            ("update <version>", "install that version (also to go back)"),
            ("--version", "print the version"),
        ],
    ),
];

fn usage(p: Paint) -> String {
    let mut out = format!(
        "{} {}: one MCP endpoint for all your agents\n\n{} mcp-hub <command>\n",
        p.bold("mcp-hub"),
        env!("CARGO_PKG_VERSION"),
        p.bold("Usage:"),
    );
    for (heading, commands) in COMMANDS {
        out.push_str(&format!("\n{}\n", p.bold(heading)));
        for (command, what) in *commands {
            // A long command gets its own line.
            if command.len() > 24 {
                out.push_str(&format!("  {}\n  {:26}{what}\n", p.cyan(command), ""));
            } else {
                out.push_str(&format!("  {}{what}\n", p.cyan(format!("{command:26}"))));
            }
        }
    }
    out.push_str(&format!(
        "\n{} {}",
        p.bold("Config:"),
        config_path().display()
    ));
    if let Ok(store) = SecretStore::from_env()
        && matches!(store, SecretStore::Files(_))
    {
        out.push_str(&format!("\n{} {}", p.bold("Secrets:"), store.describe()));
    }
    out
}

fn upstreams(config: &Config, store: &SecretStore) -> Vec<Arc<Upstream>> {
    config
        .servers
        .iter()
        .map(|s| Upstream::new(s.clone(), store.clone()))
        .collect()
}

/// The keyring may be locked or unreachable right after boot: wait for it instead of exiting.
async fn wait_for_token(store: &SecretStore) -> String {
    let mut warned = false;
    loop {
        let problem =
            match tokio::time::timeout(Duration::from_secs(120), store.get(TOKEN_KEY)).await {
                Ok(Ok(Some(token))) => return token,
                Ok(Ok(None)) => format!(
                    "no inbound token in {} yet (run \"mcp-hub token\")",
                    store.describe()
                ),
                Ok(Err(e)) => format!("{e:#}"),
                Err(_) => "keyring did not answer (locked?)".to_owned(),
            };
        if !warned {
            tracing::warn!("{problem}; retrying every 10s");
            warned = true;
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

async fn serve(config: Config, store: SecretStore) -> Result<()> {
    store.check()?;
    let listener = http::bind(config.port)
        .await
        .with_context(|| format!("cannot listen on 127.0.0.1:{}", config.port))?;
    let token = wait_for_token(&store).await;
    let activity = match &config.activity {
        Some(dir) => Activity::open(dir),
        None => Activity::off(),
    };
    let stats = Stats::open(&stats::state_dir()).with_activity(activity.clone());
    stats.record(
        "hub",
        serde_json::json!({"version": env!("CARGO_PKG_VERSION"), "servers": config.servers.len()}),
    );
    let servers = config.servers.iter();
    let upstreams: Vec<_> = servers
        .map(|s| Upstream::with(s.clone(), store.clone(), Timings::default(), stats.clone()))
        .collect();
    for upstream in &upstreams {
        upstream.keep_tools_in(&stats::state_dir().join("tools"));
    }
    activity.watch(&upstreams);
    let mut hub = Hub::with_stats(upstreams, stats);
    if !config.skills {
        hub = hub.without_own_skill();
    }
    mcp_hub::results::sweep(&stats::state_dir().join("results"));
    let names: Vec<_> = hub
        .upstreams()
        .iter()
        .map(|u| u.name().to_owned())
        .collect();
    tracing::info!("mcp-hub listening on http://127.0.0.1:{}/mcp", config.port);
    tracing::info!(
        "upstreams: {}",
        if names.is_empty() {
            "(none)".into()
        } else {
            names.join(", ")
        }
    );

    let shutdown = CancellationToken::new();
    let signal = shutdown.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal as unix_signal};
            let mut term = unix_signal(SignalKind::terminate()).expect("SIGTERM handler");
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
        signal.cancel();
    });
    http::serve_with(listener, hub.clone(), &token, Some(store), shutdown).await?;
    // All at once: a command server gets a moment to exit before it is killed.
    futures::future::join_all(hub.upstreams().iter().map(|u| u.close())).await;
    activity.stop();
    tracing::info!("mcp-hub stopped");
    Ok(())
}

/// "1 tool", "2 tools".
fn tools(n: usize) -> &'static str {
    if n == 1 { "tool" } else { "tools" }
}

/// One server's line in `status`: its tool count, or what is wrong. `width` is that of the
/// longest name.
/// With the MCP version it speaks, if known, and how many skills it serves, if any.
fn status_line(
    p: Paint,
    width: usize,
    name: &str,
    result: &Result<usize, String>,
    protocol: Option<&str>,
    skills: Option<usize>,
) -> String {
    let skills = skills.filter(|n| *n > 0);
    let skills = skills.map(|n| format!(", {n} skill{}", if n == 1 { "" } else { "s" }));
    let skills = skills.unwrap_or_default();
    if !p.on {
        // Plain, as before colors: scripts may read it.
        let protocol = protocol.map(|v| format!(" (MCP {v})")).unwrap_or_default();
        return match result {
            Ok(n) => format!("ok    {name}: {n} tools{skills}{protocol}"),
            Err(e) => format!("FAIL  {name}: {e}"),
        };
    }
    let name = p.bold(format!("{name:width$}"));
    match result {
        Ok(n) => {
            let protocol = protocol.map(|v| format!("  MCP {v}")).unwrap_or_default();
            let tools = format!("{:6}{skills}{protocol}", tools(*n));
            format!("  {}{name}  {n:>3} {}", p.ok(""), p.dim(tools.trim_end()))
        }
        Err(e) => format!(
            "  {}{name}  {}",
            p.fail(""),
            p.wrap(e, ui::width(), 2 + 2 + width + 2)
        ),
    }
}

/// The last line of `status` on a terminal: "3 ok, 1 failing · 70 tools".
fn status_summary(p: Paint, results: &[Result<usize, String>]) -> String {
    let failing = results.iter().filter(|r| r.is_err()).count();
    let total: usize = results.iter().filter_map(|r| r.as_ref().ok()).sum();
    let servers = if failing == 0 {
        p.green(match results.len() {
            1 => "the server is ok".to_owned(),
            n => format!("all {n} servers ok"),
        })
    } else {
        format!(
            "{} ok, {}",
            results.len() - failing,
            p.red(format!("{failing} failing"))
        )
    };
    format!("\n  {servers} {} {total} {}", p.dim("·"), tools(total))
}

/// `mcp-hub status`: asked of the running hub, which has the servers' credentials at hand;
/// only if none runs does this connect to each server itself (and read each one's
/// credentials from the keyring). With `--json`, the servers' states as JSON, for scripts.
async fn status(config: Config, store: SecretStore, as_json: bool) -> Result<bool> {
    let p = ui::out();
    let asked = match store.get(TOKEN_KEY).await? {
        Some(token) => http::status(config.port, &token).await,
        None => Ok(None),
    };
    let note = |plain: String, styled: String| {
        if !as_json {
            println!("{}", if p.on { styled } else { plain });
        }
    };
    let servers = match asked {
        Ok(Some(servers)) => Some(servers),
        Ok(None) => {
            note(
                "(No hub running that can say: asking each server from here.)".into(),
                format!(
                    "{}No hub running: asking each server from here.\n",
                    p.warn("")
                ),
            );
            None
        }
        Err(e) => {
            note(
                format!("({e:#}: asking each server from here.)"),
                format!("{}{e:#}: asking each server from here.\n", p.warn("")),
            );
            None
        }
    };
    let from_hub = servers.is_some();
    let servers = match servers {
        Some(servers) => servers,
        None => {
            let mut servers = Vec::new();
            for upstream in upstreams(&config, &store) {
                let listed = upstream.list_tools().await;
                let (tools, unlisted, missing) =
                    mcp_hub::hub::tool_report(&upstream.server, listed);
                let auth = upstream.sign_in().await.map(String::from);
                servers.push(http::ServerStatus {
                    auth,
                    name: upstream.name().to_owned(),
                    tools: tools.as_ref().ok().copied(),
                    error: tools.err(),
                    protocol: upstream.protocol(),
                    skills: None,
                    unlisted,
                    missing,
                });
                upstream.close().await;
            }
            servers
        }
    };
    let result = |server: &http::ServerStatus| match (server.tools, &server.error) {
        (Some(tools), _) => Ok(tools),
        (None, error) => Err(error.clone().unwrap_or_else(|| "no answer".into())),
    };
    let results: Vec<_> = servers.iter().map(result).collect();
    if as_json {
        println!("{}", serde_json::to_string_pretty(&servers)?);
        return Ok(results.iter().all(Result::is_ok));
    }
    let width = servers.iter().map(|s| s.name.len()).max().unwrap_or(0);
    for (server, result) in servers.iter().zip(&results) {
        let protocol = server.protocol.as_deref();
        let skills = server.skills.as_ref().map(Vec::len);
        let line = status_line(p, width, &server.name, result, protocol, skills);
        println!("{line}");
    }
    for warning in tool_warnings(&servers) {
        note(warning.clone(), format!("\n{}{warning}", p.warn("")));
    }
    if from_hub {
        for warning in skill_warnings(&config, &servers) {
            note(warning.clone(), format!("\n{}{warning}", p.warn("")));
        }
        let running: Vec<_> = servers.iter().map(|s| s.name.as_str()).collect();
        let configured: Vec<_> = config.servers.iter().map(|s| s.name.as_str()).collect();
        if running != configured {
            let restart = update::start_command();
            note(
                format!(
                    "The config changed since the hub started: restart it to apply ({restart})."
                ),
                format!(
                    "\n{}The config changed since the hub started. To apply it, restart it:\n    {}",
                    p.warn(""),
                    p.cyan(restart)
                ),
            );
        }
    }
    let instructions = mcp_hub::hub::instructions_of(config.servers.iter())
        .chars()
        .count();
    if instructions > mcp_hub::hub::INSTRUCTIONS_LIMIT {
        let warning = format!(
            "The hub's instructions, with every server's description, are {instructions} characters: \
             Claude Code reads only the first {}. Shorten the descriptions.",
            mcp_hub::hub::INSTRUCTIONS_LIMIT
        );
        note(warning.clone(), format!("\n{}{warning}", p.warn("")));
    }
    if p.on && !results.is_empty() {
        println!("{}", status_summary(p, &results));
    }
    Ok(results.iter().all(Result::is_ok))
}

/// What differs between the tools a server offers and those its config names: tools its
/// `tools` leaves out (a new one is never let through on its own), and tools the config
/// names that it does not offer (a typo, or one it renamed or dropped).
fn tool_warnings(servers: &[http::ServerStatus]) -> Vec<String> {
    let mut warnings = Vec::new();
    for server in servers {
        if !server.unlisted.is_empty() {
            let n = server.unlisted.len();
            warnings.push(format!(
                "{} offers {n} {} that its \"tools\" leaves out: {}.",
                server.name,
                tools(n),
                server.unlisted.join(", ")
            ));
        }
        if !server.missing.is_empty() {
            warnings.push(format!(
                "{} does not offer {}, which its config names.",
                server.name,
                server.missing.join(", ")
            ));
        }
    }
    warnings
}

/// What is wrong with the skills agents get, as the running hub listed them: a name two
/// skills share (the hub passes on only the first), or more skills than Claude Code shows.
fn skill_warnings(config: &Config, servers: &[http::ServerStatus]) -> Vec<String> {
    let mut seen: Vec<(&str, &str)> = Vec::new();
    if config.skills {
        seen.push(("mcp-hub", "the hub"));
    }
    let mut warnings = Vec::new();
    for server in servers {
        for skill in server.skills.iter().flatten() {
            match seen.iter().find(|(name, _)| name == skill) {
                Some((_, first)) => warnings.push(format!(
                    "{}'s skill {skill} is left out: {first} has one of that name.",
                    server.name
                )),
                None => seen.push((skill, &server.name)),
            }
        }
    }
    if seen.len() > mcp_hub::hub::SKILLS_LIMIT {
        warnings.push(format!(
            "Agents get {} skills, and Claude Code shows only {} of one server (the hub is one). \
             Give some servers \"skills\": false.",
            seen.len(),
            mcp_hub::hub::SKILLS_LIMIT
        ));
    }
    warnings
}

/// `mcp-hub stats`: the record of the last days, and the tools the running hub lists.
async fn show_stats(config: Config, store: SecretStore, options: &[String]) -> Result<()> {
    let (mut days, mut all, mut as_json) = (7, false, false);
    let mut options = options.iter().map(String::as_str);
    while let Some(option) = options.next() {
        match (option, options.clone().next().and_then(|n| n.parse().ok())) {
            ("--days", Some(n)) => {
                days = n;
                options.next();
            }
            ("--all", _) => all = true,
            ("--json", _) => as_json = true,
            _ => bail!("usage: mcp-hub stats [--days N] [--all] [--json]"),
        }
    }
    let tools = match store.get(TOKEN_KEY).await {
        Ok(Some(token)) => stats::listed_tools(config.port, &token).await.ok(),
        _ => None,
    };
    let listed = tools
        .as_ref()
        .map(|(tools, text)| (&tools[..], text.as_str()));
    let summary = stats::summary(&stats::state_dir(), days, listed);
    if as_json {
        println!("{summary}");
    } else {
        print!("{}", stats::render(&summary, all));
    }
    Ok(())
}

async fn token(store: SecretStore, rotate: bool) -> Result<()> {
    let existing = store.get(TOKEN_KEY).await?;
    let old = if rotate { existing.clone() } else { None };
    let existing = existing.filter(|_| !rotate);
    let value = match existing {
        Some(v) => v,
        None => {
            let mut bytes = [0u8; 32];
            getrandom::fill(&mut bytes)
                .map_err(|e| anyhow::anyhow!("no system randomness: {e}"))?;
            let v = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
            store.set(TOKEN_KEY, &v).await?;
            v
        }
    };
    // The running hub still takes the old token: have it read the new one.
    if let Some(old) = old {
        let told = match load_config() {
            Ok(config) => http::reload_token(config.port, &old).await,
            Err(e) => Err(e),
        };
        let p = ui::err();
        match told {
            Ok(http::Reloaded::Yes) => eprintln!(
                "{}The running hub takes only the new token from now on.",
                p.ok("")
            ),
            Ok(http::Reloaded::NotRunning) => {}
            Ok(http::Reloaded::TooOld) => eprintln!(
                "{}The running hub is an older version and still takes the old token: \
                 restart it with {}",
                p.warn(""),
                p.cyan(update::start_command())
            ),
            Err(e) => eprintln!(
                "{}could not hand the new token to the running hub ({e:#}). \
                 Restart it with {}",
                p.warn("mcp-hub: "),
                p.cyan(update::start_command())
            ),
        }
    }
    println!("{value}");
    Ok(())
}

/// `mcp-hub check`: whether the hub answers, for scripts.
async fn check(options: &[String]) -> Result<bool> {
    let wait = match options {
        [] => 0,
        [flag, n] if flag == "--wait" => n.parse().context("usage: mcp-hub check [--wait N]")?,
        _ => bail!("usage: mcp-hub check [--wait N]"),
    };
    let port = load_config()?.port;
    let p = ui::out();
    let deadline = std::time::Instant::now() + Duration::from_secs(wait);
    loop {
        let found = http::probe(port).await;
        if found == http::Probe::Hub {
            let url = format!("http://127.0.0.1:{port}/mcp");
            println!("{}mcp-hub is running on {}", p.ok(""), p.cyan(url));
            return Ok(true);
        }
        if std::time::Instant::now() >= deadline {
            let why = match found {
                http::Probe::Other(status) => format!(
                    "Another program answers on 127.0.0.1:{port} (HTTP {status}), not mcp-hub: \
                     stop it, or give the hub another \"port\" in the config."
                ),
                http::Probe::Silent => format!(
                    "Something holds 127.0.0.1:{port} but does not answer: a hub that is still \
                     starting or waits for the keyring (on macOS, look for a Keychain dialog)."
                ),
                _ => format!("Nothing listens on 127.0.0.1:{port}: the hub is not running."),
            };
            println!("{}{}", p.fail(""), p.wrap(&why, ui::width(), 2));
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Read a secret: hidden prompt on a terminal, otherwise the piped input.
fn read_secret(prompt: &str) -> Result<String> {
    if std::io::stdin().is_terminal() {
        Ok(rpassword::prompt_password(prompt)?.trim().to_owned())
    } else {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        Ok(s.trim().to_owned())
    }
}

async fn set_token(
    config: Config,
    store: SecretStore,
    name: &str,
    var: Option<&str>,
) -> Result<()> {
    let server = config.server(name)?;
    if let Auth::BearerFile(path) = &server.auth {
        bail!(
            "{name} reads its token from {} (\"bearerFile\"): put a new one there",
            path.display()
        );
    }
    let secret_env = match &server.endpoint {
        Endpoint::Stdio(stdio) => stdio.secret_env.as_slice(),
        Endpoint::Http(_) => &[],
    };
    let (key, what) = match var {
        None if server.auth == Auth::Bearer => (format!("{name}:bearer"), "token".to_owned()),
        Some(var) if secret_env.iter().any(|v| v == var) => {
            (secret_env_key(name, var), var.to_owned())
        }
        Some(_) if server.auth == Auth::Bearer => bail!("usage: mcp-hub set-token {name}"),
        _ if !secret_env.is_empty() => {
            bail!(
                "usage: mcp-hub set-token {name} <VAR>, with VAR one of: {}",
                secret_env.join(", ")
            )
        }
        _ => bail!("server \"{name}\" is not configured with \"bearer\": true or \"secretEnv\""),
    };
    let value = read_secret(&format!("{name} {what} (input hidden): "))?;
    // Bearer tokens go in an HTTP header; an environment variable may hold anything but empty.
    if value.is_empty() || (var.is_none() && value.chars().any(char::is_whitespace)) {
        bail!("empty or malformed value, nothing stored");
    }
    let previous = store.get(&key).await?;
    store.set(&key, &value).await?;

    let mut missing = Vec::new();
    for v in secret_env {
        if store.get(&secret_env_key(name, v)).await?.is_none() {
            missing.push(v.as_str());
        }
    }
    if !missing.is_empty() {
        let p = ui::out();
        println!(
            "{}Stored {what} for {name}. {}Still to set: {}.",
            p.ok(""),
            p.warn(""),
            missing.join(", ")
        );
        return Ok(());
    }
    let upstream = Upstream::new(server.clone(), store.clone());
    let result = upstream.list_tools().await;
    upstream.close().await;
    match result {
        Ok(tools) => {
            let p = ui::out();
            println!(
                "{}Stored {what} for {name}: {} tools available.",
                p.ok(""),
                tools.len()
            );
            Ok(())
        }
        Err(e) => {
            match previous {
                Some(p) => store.set(&key, &p).await?,
                None => store.delete(&key).await?,
            }
            bail!("{name} failed with this value, nothing stored ({e})")
        }
    }
}

async fn logout(config: Config, store: SecretStore, name: &str) -> Result<()> {
    for key in credential_keys(config.server(name)?) {
        store.delete(&key).await?;
    }
    println!("{}Removed stored credentials for {name}.", ui::out().ok(""));
    Ok(())
}

async fn run(args: &[String]) -> Result<ExitCode> {
    let store = SecretStore::from_env()?;
    let arg = args.get(1).map(String::as_str);
    if let [cmd, name, flag] = args
        && cmd == "login"
        && flag == "--paste"
    {
        login(&load_config()?, &store, name, true).await?;
        return Ok(ExitCode::SUCCESS);
    }
    if let [cmd, name, var] = args
        && cmd == "set-token"
    {
        set_token(load_config()?, store, name, Some(var)).await?;
        return Ok(ExitCode::SUCCESS);
    }
    if args.first().map(String::as_str) == Some("check") {
        let running = check(&args[1..]).await?;
        return Ok(if running {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    if args.first().map(String::as_str) == Some("import") {
        mcp_hub::import::import(&store, &args[1..]).await?;
        return Ok(ExitCode::SUCCESS);
    }
    if args.first().map(String::as_str) == Some("stats") {
        show_stats(load_config()?, store, &args[1..]).await?;
        return Ok(ExitCode::SUCCESS);
    }
    match (args.first().map(String::as_str), arg) {
        (Some("serve"), None) => serve(load_config()?, store).await?,
        (Some("login"), Some(name)) => login(&load_config()?, &store, name, false).await?,
        (Some("logout"), Some(name)) => logout(load_config()?, store, name).await?,
        (Some("set-token"), Some(name)) => set_token(load_config()?, store, name, None).await?,
        (Some("status"), None | Some("--json")) => {
            if !status(load_config()?, store, arg.is_some()).await? {
                return Ok(ExitCode::FAILURE);
            }
        }
        (Some("token"), None) => token(store, false).await?,
        (Some("token"), Some("--rotate")) => token(store, true).await?,
        (Some("connect"), None) => {
            let config = load_config()?;
            let skip = connect::skipped(&config, connect::env_is_set);
            let (input, output) = (tokio::io::stdin(), tokio::io::stdout());
            connect::run(config.port, store, skip, input, output).await?
        }
        (Some("headers"), None) => {
            let skip = connect::skipped(&load_config()?, connect::env_is_set);
            let headers: serde_json::Map<String, serde_json::Value> =
                connect::headers(&store, &skip)
                    .await?
                    .into_iter()
                    .map(|(name, value)| (name.to_owned(), value.into()))
                    .collect();
            println!("{}", serde_json::Value::Object(headers));
        }
        (Some("update"), None) => update::update(None, false).await?,
        (Some("update"), Some("--check")) => update::update(None, true).await?,
        (Some("update"), Some(version)) => update::update(Some(version), false).await?,
        (Some("--version" | "version"), None) => println!("mcp-hub {}", env!("CARGO_PKG_VERSION")),
        (Some("help" | "--help" | "-h"), None) => println!("{}", usage(ui::out())),
        _ => {
            eprintln!("{}", usage(ui::err()));
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn init_logging(serving: bool) {
    use tracing_subscriber::EnvFilter;
    // Other commands say themselves what failed: not what the hub's log would also say.
    let default = if serving {
        "info,rmcp=warn"
    } else {
        "warn,rmcp=off,mcp_hub::upstream=error"
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_ansi(std::io::stderr().is_terminal());
    // journald already timestamps every line.
    if std::env::var_os("JOURNAL_STREAM").is_some() {
        builder.without_time().init();
    } else {
        builder.init();
    }
}

/// Agents may start `mcp-hub connect` with a bare environment (Codex passes on a handful of
/// variables), and the keyring is reached over the session bus: point at the usual socket.
#[cfg(target_os = "linux")]
fn find_session_bus() {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
        return;
    }
    let dir = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => std::path::PathBuf::from(dir),
        // SAFETY: getuid has no preconditions and cannot fail.
        None => format!("/run/user/{}", unsafe { libc::getuid() }).into(),
    };
    let bus = dir.join("bus");
    if bus.exists() {
        // SAFETY: called first thing in main, before any other thread exists.
        unsafe {
            std::env::set_var(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", bus.display()),
            )
        };
    }
}

fn main() -> ExitCode {
    #[cfg(target_os = "linux")]
    find_session_bus();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str);
    init_logging(command == Some("serve"));
    let mut runtime = if matches!(command, Some("connect" | "headers")) {
        // One of these runs per agent session: keep it to a single thread.
        tokio::runtime::Builder::new_current_thread()
    } else {
        // Two workers: the hub mostly waits on sockets, and with glibc every extra worker
        // thread keeps its own malloc arena, each holding on to the memory of the largest
        // burst it served.
        let mut runtime = tokio::runtime::Builder::new_multi_thread();
        runtime.worker_threads(2);
        runtime
    };
    let runtime = runtime.enable_all().build().expect("tokio runtime");
    let result = runtime.block_on(run(&args));
    // Not to wait on a task that is stuck, such as a keychain read waiting for a dialog.
    runtime.shutdown_timeout(Duration::from_secs(1));
    match result {
        Ok(code) => code,
        Err(e) => {
            let p = ui::err();
            if p.on {
                eprintln!("{}: {e:#}", p.red(p.bold("error")));
            } else {
                eprintln!("mcp-hub: {e:#}");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_of_skills_agents_cannot_tell_apart_or_see() {
        let config = mcp_hub::config::parse_config(r#"{"servers":{}}"#).unwrap();
        let server = |name: &str, skills: Vec<String>| http::ServerStatus {
            name: name.into(),
            tools: Some(1),
            error: None,
            protocol: None,
            skills: Some(skills),
            unlisted: Vec::new(),
            missing: Vec::new(),
            auth: None,
        };
        let servers = [
            server("a", vec!["deploy".into(), "mcp-hub".into()]),
            server("b", vec!["deploy".into()]),
        ];
        assert_eq!(
            skill_warnings(&config, &servers),
            [
                "a's skill mcp-hub is left out: the hub has one of that name.",
                "b's skill deploy is left out: a has one of that name.",
            ]
        );
        let many = (0..100).map(|i| format!("s{i}")).collect();
        let warnings = skill_warnings(&config, &[server("c", many)]);
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].starts_with("Agents get 101 skills"),
            "{warnings:?}"
        );
    }
}
