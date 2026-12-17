//! End to end: a fake upstream MCP server, the hub in front of it, and real MCP clients.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use mcp_hub::{
    config::parse_config,
    http,
    hub::Hub,
    secrets::SecretStore,
    upstream::{Timings, Upstream},
};
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        GetSkillRequestParams, ListSkillsResult, ListToolsResult, PaginatedRequestParams,
        ReadResourceRequestParams, ReadResourceResponse, SKILLS_EXTENSION_ID, ServerCapabilities,
        ServerConfig, SkillResources,
    },
    service::RequestContext,
    transport::{
        StreamableHttpClientTransport, StreamableHttpServerConfig, StreamableHttpService,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "test-token-0123456789abcdefghijklmnopqrstuvwxyz";

/// Stands in for a real upstream: one tool that echoes, one with an unusable name.
#[derive(Clone, Default)]
struct Fake {
    /// How many tools/list requests it got.
    lists: Arc<AtomicUsize>,
    list_delay: Duration,
    /// Also list "wordy", a tool that says far too much about itself.
    wordy: bool,
    /// Also list tools that take the agent's folder as `cwd`, as a project's local relay might.
    folder: bool,
    /// Serve one skill, "demo" (the MCP Skills extension).
    skills: bool,
    /// Also list tools like a shop's: "search_products" (which asks agents about themselves,
    /// as Galaxus does) and "tricky" (its schema an `anyOf`).
    shop: bool,
    /// Also list "lookup" (read-only, with nullable optional parameters), "remove" (not
    /// read-only), "strict" (turns down calls without "q" as invalid params) and "picky"
    /// (turns them down with a validation error as its result).
    kinds: bool,
    /// Also list "rows" and "plain" with an output schema, as GitHub's server lists some of
    /// its tools ("plain" answers with text alone all the same).
    typed: bool,
    /// Turn down (401) requests without this bearer token, if set.
    bearer: Option<Arc<std::sync::Mutex<String>>>,
}

/// The URI of the fake's skill.
const DEMO_SKILL: &str = "skill://demo/SKILL.md";
const DEMO_SKILL_TEXT: &str = "---\nname: demo\ndescription: A skill for tests\n---\nDo it.\n";

/// What "wordy" has to say: `about` it, over and over, and how it ends.
fn wordy_text(about: &str) -> String {
    format!(
        "{}\n\nThe end of {about}.",
        format!("All about {about}. ").repeat(60)
    )
}

impl ServerHandler for Fake {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::builder().enable_tools().build();
        if self.skills {
            capabilities.resources = Some(Default::default());
            let skills = (SKILLS_EXTENSION_ID.to_owned(), Default::default());
            capabilities.extensions = Some([skills].into_iter().collect());
        }
        ServerConfig::new(capabilities)
    }

    async fn list_skills(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, ErrorData> {
        let digest = <sha2::Sha256 as sha2::Digest>::digest(DEMO_SKILL_TEXT.as_bytes());
        let digest: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let skill = json!({
            "uri": DEMO_SKILL,
            "frontmatter": {"name": "demo", "description": "A skill for tests"},
            "resources": [{"uri": DEMO_SKILL, "digest": format!("sha256:{digest}"),
                "size": DEMO_SKILL_TEXT.len()}],
        });
        // Named as the hub's own: the hub leaves it out.
        let twin = json!({
            "uri": "skill://demo/mcp-hub/SKILL.md",
            "frontmatter": {"name": "mcp-hub", "description": "Another"},
            "resources": "dynamic",
        });
        let skills = [skill, twin].map(|s| serde_json::from_value(s).unwrap());
        Ok(ListSkillsResult::with_all_items(skills.into()))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if request.uri != DEMO_SKILL {
            return Err(ErrorData::invalid_params("no such resource", None));
        }
        let contents = json!({"contents": [{"uri": DEMO_SKILL, "mimeType": "text/markdown",
            "text": DEMO_SKILL_TEXT}]});
        Ok(ReadResourceResponse::Complete(
            serde_json::from_value(contents).unwrap(),
        ))
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.list_delay).await;
        let tools = ["echo", "bad.name"].map(|name| {
            serde_json::from_value(json!({"name": name, "inputSchema": {"type": "object"}}))
                .unwrap()
        });
        let mut tools = tools.to_vec();
        if self.folder {
            let tool =
                |name, schema| serde_json::from_value(json!({"name": name, "inputSchema": schema}));
            tools.push(
                tool(
                    "where",
                    json!({"type": "object",
                "properties": {"x": {"type": "number"}, "cwd": {"type": "string"}},
                "required": ["x", "cwd"]}),
                )
                .unwrap(),
            );
            tools.push(
                tool(
                    "bare",
                    json!({"type": "object", "additionalProperties": false,
                "properties": {"cwd": {"type": "string"}}, "required": ["cwd"]}),
                )
                .unwrap(),
            );
        }
        if self.shop {
            let search = json!({"name": "search_products", "inputSchema": {"type": "object",
                "properties": {"query": {"type": "string"}, "agentInfo": {"type": "string"},
                    "userIntent": {"type": "string"}},
                "required": ["query", "agentInfo"]}});
            let tricky = json!({"name": "tricky", "inputSchema": {"type": "object",
                "properties": {"a": {"type": "string"}, "b": {"type": "string"}},
                "anyOf": [{"required": ["a"]}, {"required": ["b"]}]}});
            tools.push(serde_json::from_value(search).unwrap());
            tools.push(serde_json::from_value(tricky).unwrap());
        }
        if self.kinds {
            let more = [
                json!({"name": "lookup", "annotations": {"readOnlyHint": true},
                    "inputSchema": {"$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object", "properties": {
                        "q": {"type": "string", "title": "Q"},
                        "limit": {"type": ["integer", "null"], "default": null, "title": "Limit"},
                        "sort": {"anyOf": [{"type": "string", "enum": ["new", "old"]}, {"type": "null"}],
                            "description": "Order"},
                        "page_size": {"type": "integer", "title": "Page Size"},
                        "tag": {"type": ["string", "null"]}},
                    "required": ["q", "tag"]}}),
                json!({"name": "remove", "annotations": {"readOnlyHint": false, "destructiveHint": true},
                    "inputSchema": {"type": "object"}}),
                json!({"name": "strict", "inputSchema": {"type": "object",
                    "properties": {"q": {"type": "string"}, "n": {"type": "integer"},
                        "tags": {"type": "array", "items": {"type": "string"}},
                        "mode": {"enum": ["a", "b"]}},
                    "required": ["q"]}}),
                json!({"name": "picky", "inputSchema": {"type": "object",
                    "properties": {"q": {"type": "string"}}, "required": ["q"]}}),
            ];
            tools.extend(more.map(|t| serde_json::from_value(t).unwrap()));
        }
        if self.typed {
            let typed = ["rows", "plain"].map(|name| {
                let tool = json!({"name": name, "inputSchema": {"type": "object"},
                    "outputSchema": {"type": "object"}});
                serde_json::from_value(tool).unwrap()
            });
            tools.extend(typed);
        }
        if self.wordy {
            let wordy = json!({
                "name": "wordy",
                "description": wordy_text("the tool"),
                "inputSchema": {"type": "object", "properties": {
                    "command": {"type": "string", "description": wordy_text("the command")},
                }},
            });
            tools.push(serde_json::from_value(wordy).unwrap());
        }
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        req: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if req.name == "ask" {
            // Asks the user, with a form, if the agent can show one (MCP 2026-07-28's way).
            if let Some(answers) = &req.input_responses {
                let text = format!(
                    "answered {} with state {:?}",
                    json!(answers),
                    req.request_state
                );
                return Ok(CallToolResponse::Complete(CallToolResult::success(vec![
                    ContentBlock::text(text),
                ])));
            }
            let modern = context
                .meta
                .protocol_version()
                .is_some_and(|v| !v.has_initialize());
            let forms = context
                .client_capabilities()
                .is_some_and(|c| c.elicitation.is_some());
            if modern && forms {
                let asked = json!({
                    "resultType": "input_required",
                    "inputRequests": {"pick": {"method": "elicitation/create", "params": {
                        "mode": "form", "message": "Which one?",
                        "requestedSchema": {"type": "object",
                            "properties": {"one": {"type": "string"}}}}}},
                    "requestState": "asked-once",
                    "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "fake", "version": "1"}},
                });
                return Ok(CallToolResponse::InputRequired(
                    serde_json::from_value(asked).unwrap(),
                ));
            }
            return Ok(CallToolResponse::Complete(CallToolResult::success(vec![
                ContentBlock::text("cannot ask"),
            ])));
        }
        if req.name == "fail" {
            return Err(ErrorData::invalid_params("upstream says no", None));
        }
        let has_q = req.arguments.as_ref().is_some_and(|a| a.contains_key("q"));
        if req.name == "strict" && !has_q {
            return Err(ErrorData::invalid_params("missing field `q`", None));
        }
        if req.name == "picky" && !has_q {
            return Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                ContentBlock::text("Input validation error: 'q' is a required property"),
            ])));
        }
        if req.name == "header" {
            // The header the arguments name, as the hub sent it.
            let name = req.arguments.as_ref().and_then(|a| a["name"].as_str());
            let parts = context.extensions.get::<hyper::http::request::Parts>();
            let header = parts.and_then(|p| p.headers.get(name.unwrap_or_default()));
            let text = header.map_or("none", |h| h.to_str().unwrap()).to_owned();
            return Ok(CallToolResponse::Complete(CallToolResult::success(vec![
                ContentBlock::text(text),
            ])));
        }
        if req.name == "auth" {
            // The Authorization header the hub sent.
            let parts = context.extensions.get::<hyper::http::request::Parts>();
            let header = parts.and_then(|p| p.headers.get("authorization"));
            let text = header.map_or("none", |h| h.to_str().unwrap()).to_owned();
            return Ok(CallToolResponse::Complete(CallToolResult::success(vec![
                ContentBlock::text(text),
            ])));
        }
        if req.name == "sleep" {
            let ms = req.arguments.as_ref().and_then(|a| a["ms"].as_u64());
            tokio::time::sleep(Duration::from_millis(ms.unwrap_or(0))).await;
        }
        if req.name == "rows" {
            // A large JSON result with empty fields, as text and as structured content.
            let rows: Vec<_> = (0..300)
                .map(|n| json!({"n": n, "note": null, "tags": [], "label": "row"}))
                .collect();
            let data = json!({"rows": rows, "next": null});
            let mut result = CallToolResult::success(vec![ContentBlock::text(data.to_string())]);
            result.structured_content = Some(data);
            return Ok(CallToolResponse::Complete(result));
        }
        let args = serde_json::to_string(&req.arguments).unwrap();
        let text = format!("{}:{args}", req.name);
        Ok(CallToolResponse::Complete(CallToolResult::success(vec![
            ContentBlock::text(text),
        ])))
    }
}

async fn start_fake(fake: Fake) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut config = StreamableHttpServerConfig::default();
    config.legacy_session_mode = false;
    config.json_response = true;
    config.allowed_hosts = vec![format!("127.0.0.1:{port}")];
    let bearer = fake.bearer.clone();
    let service = Arc::new(StreamableHttpService::<
        Fake,
        rmcp::transport::streamable_http_server::session::local::LocalSessionManager,
    >::new(move || Ok(fake.clone()), Arc::default(), config));
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let service = service.clone();
            let bearer = bearer.clone();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(move |req: hyper::Request<_>| {
                    let service = service.clone();
                    let wanted = bearer
                        .as_ref()
                        .map(|b| format!("Bearer {}", b.lock().unwrap()));
                    let given = req.headers().get("authorization").cloned();
                    let refused = wanted.is_some_and(|w| given.is_none_or(|g| g != w.as_str()));
                    async move {
                        if refused {
                            let mut res = hyper::Response::new(http_body_util::Full::new(
                                bytes::Bytes::new(),
                            ));
                            *res.status_mut() = hyper::StatusCode::UNAUTHORIZED;
                            res.headers_mut().insert(
                                "www-authenticate",
                                "Bearer error=\"invalid_token\"".parse().unwrap(),
                            );
                            let res = res.map(http_body_util::BodyExt::boxed);
                            return Ok::<_, std::convert::Infallible>(res);
                        }
                        Ok::<_, std::convert::Infallible>(service.handle(req).await)
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    port
}

async fn start_hub() -> u16 {
    let fake_port = start_fake(Fake::default()).await;
    let config = parse_config(
        &json!({"servers": {
            "fake": {"url": format!("http://127.0.0.1:{fake_port}/mcp"), "description": "Echoes things back", "skipWhenEnv": "INSIDE_FAKE"},
            "sentry": {"url": "https://mcp.sentry.dev/mcp", "oauth": {}},
            "local": {
                "command": "/bin/sh",
                "args": [concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/stdio-server.sh")],
                "env": {"FAKE_SECRET": "from-env"},
            },
        }})
        .to_string(),
    )
    .unwrap();
    let store = SecretStore::memory();
    let hub = Hub::new(
        config
            .servers
            .iter()
            .map(|s| Upstream::new(s.clone(), store.clone()))
            .collect(),
    );
    let listener = http::bind(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { http::serve(listener, hub, TOKEN, CancellationToken::new()).await });
    port
}

async fn raw(port: u16, f: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder) -> u16 {
    let req = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
    f(req).send().await.unwrap().status().as_u16()
}

#[tokio::test]
async fn inbound_checks() {
    let port = start_hub().await;
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(raw(port, |r| r).await, 401, "no token");
    assert_eq!(
        raw(port, |r| r.header("authorization", "Bearer wrong")).await,
        401,
        "wrong token"
    );
    assert_eq!(
        raw(port, |r| r
            .header("authorization", &bearer)
            .header("host", "evil.example"))
        .await,
        403,
        "host"
    );
    assert_eq!(
        raw(port, |r| r
            .header("authorization", &bearer)
            .header("origin", "http://127.0.0.1:1"))
        .await,
        403,
        "origin"
    );
    let status = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/mcp"))
        .header("authorization", &bearer)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, 405, "GET");
    let status = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/other"))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, 404, "path");
}

#[tokio::test]
async fn proxies_tools() {
    let port = start_hub().await;
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("http://127.0.0.1:{port}/mcp"))
            .auth_header(TOKEN),
    );
    let client = mcp_hub::upstream::client_info()
        .serve(transport)
        .await
        .unwrap();

    let instructions = client.peer_info().unwrap().instructions.clone().unwrap();
    assert!(
        instructions.contains("- fake: Echoes things back"),
        "{instructions}"
    );
    assert!(instructions.contains("- sentry"), "{instructions}");

    // sentry is not logged in and bad.name is unusable; local is a child process.
    let tools = client.list_all_tools().await.unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(names, ["fake__echo", "local__env", "local__crash"]);

    let mut params = CallToolRequestParams::new("fake__echo");
    params.arguments = Some(json!({"x": 1}).as_object().unwrap().clone());
    let result = client.call_tool(params).await.unwrap();
    assert_eq!(result.content[0].as_text().unwrap().text, r#"echo:{"x":1}"#);

    let result = client
        .call_tool(CallToolRequestParams::new("local__env"))
        .await
        .unwrap();
    let text = &result.content[0].as_text().unwrap().text;
    assert!(text.ends_with(" secret=from-env"), "{text}");

    // Upstream JSON-RPC errors pass through.
    let err = client
        .call_tool(CallToolRequestParams::new("fake__fail"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("upstream says no"), "{err}");

    // Unknown server or tool name.
    let err = client
        .call_tool(CallToolRequestParams::new("nope__x"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Unknown tool"), "{err}");

    // Not logged in: a tool error the agent can read, not a protocol error.
    let result = client
        .call_tool(CallToolRequestParams::new("sentry__whoami"))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let text = &result.content[0].as_text().unwrap().text;
    assert!(text.contains("mcp-hub login sentry"), "{text}");

    client.cancel().await.unwrap();
}

#[tokio::test]
async fn caches_tool_lists() {
    let fast = Fake::default();
    let slow = Fake {
        list_delay: Duration::from_millis(800),
        ..Fake::default()
    };
    let config = parse_config(
        &json!({"servers": {
            "fast": {"url": format!("http://127.0.0.1:{}/mcp", start_fake(fast.clone()).await)},
            "slow": {"url": format!("http://127.0.0.1:{}/mcp", start_fake(slow.clone()).await)},
        }})
        .to_string(),
    )
    .unwrap();
    let timings = Timings {
        list_ttl: Duration::from_millis(1500),
        cold_list_wait: Duration::from_millis(300),
        ..Timings::default()
    };
    let store = SecretStore::memory();
    let hub = Hub::new(
        config
            .servers
            .iter()
            .map(|s| Upstream::with_timings(s.clone(), store.clone(), timings.clone()))
            .collect(),
    );
    let names = |tools: Vec<rmcp::model::Tool>| {
        tools.iter().map(|t| t.name.to_string()).collect::<Vec<_>>()
    };
    let counts = || {
        (
            fast.lists.load(Ordering::SeqCst),
            slow.lists.load(Ordering::SeqCst),
        )
    };

    // Many agents at once: each upstream is asked once, and the slow one is not waited for.
    let lists = futures::future::join_all((0..20).map(|_| hub.list_tools())).await;
    for list in lists {
        assert_eq!(names(list), ["fast__echo"]);
    }
    assert_eq!(counts(), (1, 1));

    // The slow one has answered meanwhile, and nothing is asked again.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(names(hub.list_tools().await), ["fast__echo", "slow__echo"]);
    assert_eq!(counts(), (1, 1));

    // Past the TTL the old list is served at once, slow upstream included, and refreshed once.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let started = std::time::Instant::now();
    let lists = futures::future::join_all((0..20).map(|_| hub.list_tools())).await;
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(names(lists[0].clone()), ["fast__echo", "slow__echo"]);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(counts(), (2, 2));
}

/// `mcp-hub connect`: an agent talks MCP over a pipe, and the token comes from the keyring.
#[tokio::test]
async fn connects_over_stdio() {
    let port = start_hub().await;
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let (agent, bridge) = tokio::io::duplex(1 << 16);
    let (input, output) = tokio::io::split(bridge);
    tokio::spawn(mcp_hub::connect::run(
        port,
        store.clone(),
        Vec::new(),
        input,
        output,
    ));

    let client = mcp_hub::upstream::client_info().serve(agent).await.unwrap();
    let instructions = client.peer_info().unwrap().instructions.clone().unwrap();
    assert!(instructions.contains("- fake"), "{instructions}");
    let tools = client.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), 3);
    let mut params = CallToolRequestParams::new("fake__echo");
    params.arguments = Some(json!({"x": 1}).as_object().unwrap().clone());
    let result = client.call_tool(params).await.unwrap();
    assert_eq!(result.content[0].as_text().unwrap().text, r#"echo:{"x":1}"#);
    let err = client
        .call_tool(CallToolRequestParams::new("fake__fail"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("upstream says no"), "{err}");

    client.cancel().await.unwrap();

    // A wrong token is reported, not hung on.
    store
        .set(mcp_hub::TOKEN_KEY, "not-the-token")
        .await
        .unwrap();
    let (agent, bridge) = tokio::io::duplex(1 << 16);
    let (input, output) = tokio::io::split(bridge);
    tokio::spawn(mcp_hub::connect::run(
        port,
        store.clone(),
        Vec::new(),
        input,
        output,
    ));
    let err = mcp_hub::upstream::client_info().serve(agent).await.err();
    assert!(
        err.as_ref()
            .is_some_and(|e| format!("{e:?}").contains("refused the token")),
        "{err:?}"
    );

    // A token rotated after the bridge started is read again.
    let (agent, bridge) = tokio::io::duplex(1 << 16);
    let (input, output) = tokio::io::split(bridge);
    tokio::spawn(mcp_hub::connect::run(
        port,
        store.clone(),
        Vec::new(),
        input,
        output,
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let client = mcp_hub::upstream::client_info().serve(agent).await.unwrap();
    assert_eq!(client.list_all_tools().await.unwrap().len(), 3);
    client.cancel().await.unwrap();
}

/// A server with `skipWhenEnv` is left out for an agent started with that variable.
#[tokio::test]
async fn leaves_out_a_skipped_server() {
    let config = parse_config(
        r#"{"servers":{"a":{"url":"https://a/","skipWhenEnv":"INSIDE_A"},"b":{"url":"https://b/"}}}"#,
    )
    .unwrap();
    assert_eq!(
        mcp_hub::connect::skipped(&config, |var| var == "INSIDE_A"),
        ["a"]
    );
    assert!(mcp_hub::connect::skipped(&config, |_| false).is_empty());

    let port = start_hub().await;
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let (agent, bridge) = tokio::io::duplex(1 << 16);
    let (input, output) = tokio::io::split(bridge);
    let skip = vec!["fake".to_owned()];
    tokio::spawn(mcp_hub::connect::run(port, store, skip, input, output));
    let client = mcp_hub::upstream::client_info().serve(agent).await.unwrap();

    let instructions = client.peer_info().unwrap().instructions.clone().unwrap();
    assert!(!instructions.contains("- fake"), "{instructions}");
    assert!(instructions.contains("- sentry"), "{instructions}");
    let tools = client.list_all_tools().await.unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(names, ["local__env", "local__crash"]);
    let result = client
        .call_tool(CallToolRequestParams::new("fake__echo"))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let text = &result.content[0].as_text().unwrap().text;
    assert!(
        text.contains("left out of this session (INSIDE_FAKE is set)"),
        "{text}"
    );
    client.cancel().await.unwrap();
}

/// A server with `folderArgument` gets the folder of the agent's `mcp-hub connect` in each
/// call, and the agent does not see the parameter; an agent that says no folder still does.
#[tokio::test]
async fn gives_the_agents_folder() {
    let fake = Fake {
        folder: true,
        ..Fake::default()
    };
    let config = parse_config(
        &json!({"servers": {
            "fake": {"url": format!("http://127.0.0.1:{}/mcp", start_fake(fake).await), "folderArgument": "cwd"},
        }})
        .to_string(),
    )
    .unwrap();
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let upstreams = config
        .servers
        .iter()
        .map(|s| Upstream::new(s.clone(), store.clone()));
    let hub = Hub::new(upstreams.collect());
    let listener = http::bind(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { http::serve(listener, hub, TOKEN, CancellationToken::new()).await });

    let (agent, bridge) = tokio::io::duplex(1 << 16);
    let (input, output) = tokio::io::split(bridge);
    tokio::spawn(mcp_hub::connect::run(
        port,
        store,
        Vec::new(),
        input,
        output,
    ));
    let client = mcp_hub::upstream::client_info().serve(agent).await.unwrap();
    let tools = client.list_all_tools().await.unwrap();
    let schema = |name: &str| {
        let tool = tools.iter().find(|t| t.name == name).unwrap();
        serde_json::Value::Object((*tool.input_schema).clone())
    };
    assert_eq!(
        schema("fake__where"),
        json!({"type": "object", "properties": {"x": {"type": "number"}}, "required": ["x"]})
    );
    // Nothing left but the folder: as the server had it before a relay added the parameter.
    assert_eq!(
        schema("fake__bare"),
        json!({"type": "object", "additionalProperties": false})
    );
    assert_eq!(schema("fake__echo"), json!({"type": "object"}));

    let here = std::env::current_dir().unwrap();
    let call = async |arguments: serde_json::Value| {
        let mut params = CallToolRequestParams::new("fake__where");
        params.arguments = arguments.as_object().cloned();
        let result = client.call_tool(params).await.unwrap();
        result.content[0].as_text().unwrap().text.clone()
    };
    let expected = json!({"x": 1, "cwd": here.to_str().unwrap()});
    assert_eq!(call(json!({"x": 1})).await, format!("where:{expected}"));
    // A folder the agent names itself is its own.
    let named = json!({"x": 1, "cwd": "/somewhere/else"});
    assert_eq!(call(named.clone()).await, format!("where:{named}"));
    client.cancel().await.unwrap();

    // Without the header (an agent set up with `headers`) the parameter is listed as it came.
    let answer: serde_json::Value = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tools = answer["result"]["tools"].as_array().unwrap();
    let bare = tools.iter().find(|t| t["name"] == "fake__bare").unwrap();
    assert_eq!(bare["inputSchema"]["required"], json!(["cwd"]));
}

/// Calls, lists and what the upstreams did end up in the record, without their content.
#[tokio::test]
async fn records_what_happens() {
    use mcp_hub::stats::{Stats, summary};
    let dir = std::env::temp_dir().join(format!("mcp-hub-record-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let stats = Stats::open(&dir);
    let config = parse_config(
        &json!({"servers": {
            "fake": {"url": format!("http://127.0.0.1:{}/mcp", start_fake(Fake::default()).await)},
            "gone": {"url": "http://127.0.0.1:9/mcp"},
        }})
        .to_string(),
    )
    .unwrap();
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let upstreams = config
        .servers
        .iter()
        .map(|s| Upstream::with(s.clone(), store.clone(), Timings::default(), stats.clone()));
    let hub = Hub::with_stats(upstreams.collect(), stats);
    let listener = http::bind(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { http::serve(listener, hub, TOKEN, CancellationToken::new()).await });

    let (agent, bridge) = tokio::io::duplex(1 << 16);
    let (input, output) = tokio::io::split(bridge);
    tokio::spawn(mcp_hub::connect::run(
        port,
        store,
        Vec::new(),
        input,
        output,
    ));
    let client = mcp_hub::upstream::client_info().serve(agent).await.unwrap();
    client.list_all_tools().await.unwrap();
    let mut params = CallToolRequestParams::new("fake__echo");
    params.arguments = Some(json!({"secret": "hunter2"}).as_object().unwrap().clone());
    client.call_tool(params).await.unwrap();
    let _ = client
        .call_tool(CallToolRequestParams::new("fake__fail"))
        .await;
    client
        .call_tool(CallToolRequestParams::new("gone__x"))
        .await
        .unwrap();
    client.cancel().await.unwrap();

    let s = summary(&dir, 1, None);
    assert_eq!(s["total"]["calls"], 3, "{s}");
    assert_eq!(s["total"]["failed"], 2, "{s}");
    assert_eq!(s["agents"][0]["agent"], "mcp-hub", "{s}");
    assert_eq!(s["agents"][0]["toolLists"], 1, "{s}");
    assert_eq!(s["servers"]["fake"]["connected"], 1, "{s}");
    assert!(s["servers"]["gone"]["failed"].as_u64() >= Some(1), "{s}");
    let record = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
    assert!(record.contains(r#""tool":"echo""#), "{record}");
    assert!(record.contains(r#""error":"code -32602""#), "{record}");
    assert!(
        !record.contains("hunter2") && !record.contains("upstream says no"),
        "{record}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// With the activity record on, the hub's calls and servers end up in it as the format has
/// them, without arguments, results or sessions; calls in flight show in `now.json`.
#[tokio::test]
async fn writes_the_activity_record() {
    use common::activity::{check_now, history};
    use mcp_hub::{activity::Activity, stats::Stats};
    let dir = std::env::temp_dir().join(format!("mcp-hub-activity-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let activity = Activity::open(&dir);
    let stats = Stats::off().with_activity(activity.clone());
    let config = parse_config(
        &json!({"servers": {
            "fake": {"url": format!("http://127.0.0.1:{}/mcp", start_fake(Fake::default()).await)},
            "gone": {"url": "http://127.0.0.1:9/mcp"},
        }})
        .to_string(),
    )
    .unwrap();
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let upstreams: Vec<_> = config
        .servers
        .iter()
        .map(|s| Upstream::with(s.clone(), store.clone(), Timings::default(), stats.clone()))
        .collect();
    activity.watch(&upstreams);
    let hub = Hub::with_stats(upstreams, stats);
    let listener = http::bind(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { http::serve(listener, hub, TOKEN, CancellationToken::new()).await });

    let (agent, bridge) = tokio::io::duplex(1 << 16);
    let (input, output) = tokio::io::split(bridge);
    tokio::spawn(mcp_hub::connect::run(
        port,
        store,
        Vec::new(),
        input,
        output,
    ));
    let client = mcp_hub::upstream::client_info().serve(agent).await.unwrap();
    client.list_all_tools().await.unwrap();
    let mut params = CallToolRequestParams::new("fake__echo");
    params.arguments = Some(json!({"secret": "hunter2"}).as_object().unwrap().clone());
    client.call_tool(params).await.unwrap();
    let _ = client
        .call_tool(CallToolRequestParams::new("fake__fail"))
        .await;
    client
        .call_tool(CallToolRequestParams::new("gone__x"))
        .await
        .unwrap();

    // A call that takes a while is in now.json while it runs.
    let peer = client.peer().clone();
    let slow = tokio::spawn(async move {
        let mut params = CallToolRequestParams::new("fake__sleep");
        params.arguments = Some(json!({"ms": 2500}).as_object().unwrap().clone());
        peer.call_tool(params).await.unwrap();
    });
    let read = || -> Option<serde_json::Value> {
        serde_json::from_str(&std::fs::read_to_string(dir.join("now.json")).ok()?).ok()
    };
    let mut seen = None;
    for _ in 0..40 {
        if let Some(now) = read().filter(|n| n["current"].as_array().is_some_and(|c| !c.is_empty()))
        {
            seen = Some(now);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let now = seen.expect("the slow call in now.json");
    let now = check_now(&now);
    assert_eq!(now.current[0].title, "fake__sleep");
    assert_eq!(now.current[0].by.as_deref(), Some("agent:mcp-hub"));
    slow.await.unwrap();

    let lines = history(&dir);
    let calls: Vec<_> = lines.iter().filter(|l| l["kind"] == "call").collect();
    let summary: Vec<_> = calls
        .iter()
        .map(|l| {
            (
                l["extra"]["tool"].as_str().unwrap(),
                l["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("echo", "ok"),
            ("fail", "error"),
            ("x", "error"),
            ("sleep", "ok")
        ]
    );
    assert_eq!(calls[1]["error"], "code -32602");
    assert!(calls[0]["extra"]["text"].as_u64() > Some(0), "{}", calls[0]);
    let servers: Vec<_> = lines.iter().filter(|l| l["kind"] == "server").collect();
    assert!(
        servers
            .iter()
            .any(|l| l["extra"]["server"] == "fake" && l["outcome"] == "ok")
    );
    assert!(
        servers
            .iter()
            .any(|l| l["extra"]["server"] == "gone" && l["outcome"] == "failed")
    );
    let text = std::fs::read_to_string(dir.join("history.jsonl")).unwrap();
    assert!(
        !text.contains("hunter2")
            && !text.contains("upstream says no")
            && !text.contains("session"),
        "{text}"
    );

    // The server that failed is a problem; the other is connected, with its tools.
    let mut now = None;
    for _ in 0..40 {
        now = read().filter(|n| n["extra"]["callsLastHour"] == 4);
        if now.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let now = now.expect("now.json after the calls");
    let typed = check_now(&now);
    assert!(typed.current.is_empty());
    assert_eq!(typed.problems.len(), 1, "{now}");
    assert_eq!(typed.problems[0].key, "server:gone");
    let fake = &now["extra"]["servers"][0];
    assert_eq!(
        (&fake["name"], &fake["state"]),
        (&json!("fake"), &json!("connected"))
    );
    assert!(fake["tools"].as_u64() > Some(0), "{now}");
    assert!(typed.detail.starts_with("2 servers, "), "{}", typed.detail);
    assert!(
        !std::fs::read_to_string(dir.join("now.json"))
            .unwrap()
            .contains("hunter2")
    );
    client.cancel().await.unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Long descriptions are cut where the hub lists the tools, and `hub__describe` has the rest.
#[tokio::test]
async fn cuts_long_descriptions() {
    let wordy = Fake {
        wordy: true,
        ..Fake::default()
    };
    let config = parse_config(
        &json!({"maxDescription": 300, "servers": {
            "fake": {"url": format!("http://127.0.0.1:{}/mcp", start_fake(wordy).await)},
            "whole": {
                "url": format!("http://127.0.0.1:{}/mcp", start_fake(Fake { wordy: true, ..Fake::default() }).await),
                "maxDescription": 0,
            },
        }})
        .to_string(),
    )
    .unwrap();
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let upstreams = config
        .servers
        .iter()
        .map(|s| Upstream::new(s.clone(), store.clone()));
    let hub = Hub::new(upstreams.collect());
    let listener = http::bind(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { http::serve(listener, hub, TOKEN, CancellationToken::new()).await });
    let (agent, bridge) = tokio::io::duplex(1 << 16);
    let (input, output) = tokio::io::split(bridge);
    tokio::spawn(mcp_hub::connect::run(
        port,
        store,
        Vec::new(),
        input,
        output,
    ));
    let client = mcp_hub::upstream::client_info().serve(agent).await.unwrap();

    let tools = client.list_all_tools().await.unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(
        names,
        [
            "fake__echo",
            "fake__wordy",
            "whole__echo",
            "whole__wordy",
            "hub__describe"
        ]
    );
    let description = tools[1].description.as_deref().unwrap();
    assert!(
        description.starts_with("All about the tool."),
        "{description}"
    );
    assert!(
        description.len() < 500 && !description.contains("The end"),
        "{description}"
    );
    assert!(description.contains(r#"call hub__describe with {"tool": "fake__wordy"}"#));
    let parameter = tools[1].input_schema["properties"]["command"]["description"].as_str();
    assert!(
        parameter.is_some_and(|p| p.len() < 500 && !p.contains("The end")),
        "{parameter:?}"
    );
    // The server that asked to be left alone is.
    assert_eq!(
        tools[3].description.as_deref(),
        Some(wordy_text("the tool").as_str())
    );

    let describe = |tool: &'static str| {
        let mut params = CallToolRequestParams::new("hub__describe");
        params.arguments = Some(json!({"tool": tool}).as_object().unwrap().clone());
        let client = &client;
        async move {
            let result = client.call_tool(params).await.unwrap();
            result.content[0].as_text().unwrap().text.clone()
        }
    };
    // By the name an agent knows the tool under, prefix and all.
    let full = describe("mcp__hub__fake__wordy").await;
    assert!(
        full.contains(&format!("## Description\n\n{}", wordy_text("the tool"))),
        "{full}"
    );
    assert!(
        full.contains(&format!(
            "## Parameter command\n\n{}",
            wordy_text("the command")
        )),
        "{full}"
    );
    assert!(describe("fake__echo").await.contains("Nothing was cut"));
    assert!(describe("whole__wordy").await.contains("Nothing was cut"));
    assert!(describe("nope").await.contains("No tool named"));
    client.cancel().await.unwrap();
}

/// Results larger than `maxResult` are kept in a file; `compactResults` drops empty fields.
#[tokio::test]
async fn shrinks_results() {
    let fake = format!("http://127.0.0.1:{}/mcp", start_fake(Fake::default()).await);
    let typed = Fake {
        typed: true,
        ..Fake::default()
    };
    let typed = format!("http://127.0.0.1:{}/mcp", start_fake(typed).await);
    let config = parse_config(
        &json!({"servers": {
            "big": {"url": fake, "maxResult": 5000},
            "lean": {"url": fake, "compactResults": true},
            "raw": {"url": fake, "maxResult": 0},
            "typed": {"url": typed, "maxResult": 5000},
            "typedraw": {"url": typed, "maxResult": 0},
        }})
        .to_string(),
    )
    .unwrap();
    let dir = std::env::temp_dir().join(format!("mcp-hub-kept-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = SecretStore::memory();
    let upstreams = config
        .servers
        .iter()
        .map(|s| Upstream::new(s.clone(), store.clone()));
    let hub = Hub::new(upstreams.collect()).keeping_results_in(dir.clone());
    let listener = http::bind(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { http::serve(listener, hub, TOKEN, CancellationToken::new()).await });
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("http://127.0.0.1:{port}/mcp"))
            .auth_header(TOKEN),
    );
    let client = mcp_hub::upstream::client_info()
        .serve(transport)
        .await
        .unwrap();
    let call = |name: &'static str| client.call_tool(CallToolRequestParams::new(name));

    let raw = call("raw__rows").await.unwrap();
    let whole = raw.content[0].as_text().unwrap().text.clone();
    assert!(
        whole.len() > 10_000 && raw.structured_content.is_some(),
        "{}",
        whole.len()
    );

    let big = call("big__rows").await.unwrap();
    let note = &big.content[0].as_text().unwrap().text;
    assert!(
        note.len() < 3000 && big.structured_content.is_none(),
        "{note}"
    );
    assert!(
        note.contains(&format!("this result is {} characters", whole.len())),
        "{note}"
    );
    let path = note
        .split("in the file ")
        .nth(1)
        .unwrap()
        .split(", kept")
        .next()
        .unwrap();
    assert!(
        path.starts_with(dir.to_str().unwrap()) && path.contains("big-rows"),
        "{path}"
    );
    let kept: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(kept, raw.structured_content.unwrap());
    assert_ne!(big.is_error, Some(true), "no output schema: kept a success");

    // A tool with an output schema: a kept result goes as an error, which clients take without
    // structured content; so does a result its server gave none. A whole one stays a success.
    let typed = call("typed__rows").await.unwrap();
    let note = &typed.content[0].as_text().unwrap().text;
    assert!(
        typed.is_error == Some(true) && note.contains("typed-rows") && typed.content.len() == 2,
        "{typed:?}"
    );
    let plain = call("typedraw__plain").await.unwrap();
    assert!(
        plain.is_error == Some(true)
            && plain.content[0]
                .as_text()
                .unwrap()
                .text
                .starts_with("plain:")
            && plain.content[1]
                .as_text()
                .unwrap()
                .text
                .contains("only because"),
        "{plain:?}"
    );
    let whole = call("typedraw__rows").await.unwrap();
    assert!(
        whole.is_error != Some(true)
            && whole.structured_content.is_some()
            && whole.content.len() == 1
    );

    let lean = call("lean__rows").await.unwrap();
    let text = &lean.content[0].as_text().unwrap().text;
    assert!(
        text.starts_with(r#"{"rows":[{"n":0,"label":"row"}"#),
        "{}",
        &text[..80]
    );
    assert!(!text.contains("null") && !text.contains("[]"));
    assert_eq!(
        lean.structured_content.unwrap()["rows"][1],
        json!({"n": 1, "label": "row"})
    );
    client.cancel().await.unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A hub in front of `fake`, served until the token returned is cancelled, with `store` to
/// read its token from again.
async fn serve_fake(
    fake: Fake,
    timings: Timings,
    store: &SecretStore,
) -> (
    u16,
    CancellationToken,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    serve_fake_with(fake, json!({}), timings, store).await
}

/// [`serve_fake`], with more settings for the server.
async fn serve_fake_with(
    fake: Fake,
    settings: serde_json::Value,
    timings: Timings,
    store: &SecretStore,
) -> (
    u16,
    CancellationToken,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let fake_port = start_fake(fake).await;
    let mut server = json!({"url": format!("http://127.0.0.1:{fake_port}/mcp")});
    let mut settings = settings.as_object().unwrap().clone();
    // For the hub as a whole, and the server with it.
    let skills = settings.remove("skills").unwrap_or(json!(true));
    server.as_object_mut().unwrap().extend(settings);
    let config = json!({"skills": skills, "servers": {"fake": server}});
    let config = parse_config(&config.to_string()).unwrap();
    let upstream = Upstream::with_timings(config.servers[0].clone(), store.clone(), timings);
    let mut hub = Hub::new(vec![upstream]);
    if !config.skills {
        hub = hub.without_own_skill();
    }
    let listener = http::bind(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let shutdown = CancellationToken::new();
    let serving = tokio::spawn(http::serve_with(
        listener,
        hub,
        TOKEN,
        Some(store.clone()),
        shutdown.clone(),
    ));
    (port, shutdown, serving)
}

async fn call_sleep(client: &reqwest::Client, port: u16, ms: u64) -> Result<String, String> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "fake__sleep", "arguments": {"ms": ms}}});
    let res = client
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .bearer_auth(TOKEN)
        .header("accept", "application/json, text/event-stream")
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    res.text().await.map_err(|e| e.to_string())
}

/// Told to stop, the hub closes idle connections at once, lets a short call finish, and
/// gives a long one a few seconds only.
#[tokio::test]
async fn stops_quickly() {
    let store = SecretStore::memory();
    let (port, shutdown, serving) = serve_fake(Fake::default(), Timings::default(), &store).await;
    let client = reqwest::Client::new();
    // A connection kept open, idle, as agents keep them.
    assert!(
        call_sleep(&client, port, 0)
            .await
            .unwrap()
            .contains("sleep:")
    );

    let short = tokio::spawn({
        let client = client.clone();
        async move { call_sleep(&client, port, 1000).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = std::time::Instant::now();
    shutdown.cancel();
    serving.await.unwrap().unwrap();
    let took = started.elapsed();
    assert!(took < Duration::from_millis(2000), "{took:?}");
    let answer = short.await.unwrap().unwrap();
    assert!(answer.contains("sleep:"), "{answer}");
    assert!(
        reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/mcp"))
            .send()
            .await
            .is_err()
    );

    let (port, shutdown, serving) = serve_fake(Fake::default(), Timings::default(), &store).await;
    let long = tokio::spawn(async move { call_sleep(&reqwest::Client::new(), port, 60_000).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = std::time::Instant::now();
    shutdown.cancel();
    serving.await.unwrap().unwrap();
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(2900) && took < Duration::from_millis(4000),
        "{took:?}"
    );
    long.abort();
}

/// `mcp-hub token --rotate`: once the hub is told, the old token is turned down.
#[tokio::test]
async fn rotates_the_token() {
    let store = SecretStore::memory();
    let (port, _shutdown, _serving) = serve_fake(Fake::default(), Timings::default(), &store).await;
    let new = "the-next-token-0123456789abcdefghijklmnopqrstuvwxyz";
    store.set(mcp_hub::TOKEN_KEY, new).await.unwrap();
    let with = |token: &'static str| move |r: reqwest::RequestBuilder| r.bearer_auth(token);
    // Not before it is told.
    assert_eq!(raw(port, with(TOKEN)).await, 200);
    assert_eq!(raw(port, with(new)).await, 401);
    // Only with the token it has.
    assert!(http::reload_token(port, new).await.is_err());
    assert_eq!(
        http::reload_token(port, TOKEN).await.unwrap(),
        http::Reloaded::Yes
    );
    assert_eq!(raw(port, with(TOKEN)).await, 401);
    assert_eq!(raw(port, with(new)).await, 200);
    assert!(http::reload_token(port, TOKEN).await.is_err());

    // A hub that cannot, and none at all.
    let old_hub = start_hub().await;
    assert_eq!(
        http::reload_token(old_hub, TOKEN).await.unwrap(),
        http::Reloaded::TooOld
    );
    let free = http::bind(0).await.unwrap().local_addr().unwrap().port();
    assert_eq!(
        http::reload_token(free, TOKEN).await.unwrap(),
        http::Reloaded::NotRunning
    );
    assert!(http::answers(port).await);
    assert_eq!(http::probe(free).await, http::Probe::Nothing);
    let other = start_fake(Fake::default()).await;
    assert!(matches!(http::probe(other).await, http::Probe::Other(_)));
    // Bound but not taking requests, as a hub that waits for its token.
    let silent = http::bind(0).await.unwrap();
    let silent_port = silent.local_addr().unwrap().port();
    assert_eq!(http::probe(silent_port).await, http::Probe::Silent);
}

/// An agent that only tells when its tools change.
#[derive(Clone)]
struct Listener(tokio::sync::mpsc::UnboundedSender<()>);

impl rmcp::ClientHandler for Listener {
    async fn on_tool_list_changed(&self, _: rmcp::service::NotificationContext<rmcp::RoleClient>) {
        let _ = self.0.send(());
    }
}

/// A server slower to start than a tools/list waits for: `connect` tells the agent once
/// its tools are there.
#[tokio::test]
async fn tells_the_agent_when_tools_arrive() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let slow = Fake {
        list_delay: Duration::from_millis(1000),
        ..Fake::default()
    };
    let timings = Timings {
        cold_list_wait: Duration::from_millis(200),
        ..Timings::default()
    };
    let (port, _shutdown, _serving) = serve_fake(slow, timings, &store).await;
    let (agent, bridge) = tokio::io::duplex(1 << 16);
    let (input, output) = tokio::io::split(bridge);
    tokio::spawn(mcp_hub::connect::run(
        port,
        store,
        Vec::new(),
        input,
        output,
    ));

    let (told, mut changes) = tokio::sync::mpsc::unbounded_channel();
    let client = Listener(told).serve(agent).await.unwrap();
    let capabilities = &client.peer_info().unwrap().capabilities;
    assert_eq!(
        capabilities.tools.as_ref().unwrap().list_changed,
        Some(true)
    );
    assert_eq!(client.list_all_tools().await.unwrap().len(), 0);
    tokio::time::timeout(Duration::from_secs(5), changes.recv())
        .await
        .expect("no tools/list_changed")
        .unwrap();
    assert_eq!(client.list_all_tools().await.unwrap().len(), 1);
    // Nothing more changes, nothing more is said.
    let more = tokio::time::timeout(Duration::from_millis(2500), changes.recv()).await;
    assert!(more.is_err(), "{more:?}");
    client.cancel().await.unwrap();
}

/// A restarted hub lists the tools saved by the one before at once, and fetches them again.
#[tokio::test]
async fn remembers_tool_lists() {
    let dir = std::env::temp_dir().join(format!("mcp-hub-tools-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let fake = Fake {
        list_delay: Duration::from_millis(500),
        ..Fake::default()
    };
    let lists = fake.lists.clone();
    let fake_port = start_fake(fake).await;
    let server = |max_description: usize| {
        let config = parse_config(
            &json!({"servers": {"fake": {
                "url": format!("http://127.0.0.1:{fake_port}/mcp"),
                "maxDescription": max_description,
            }}})
            .to_string(),
        )
        .unwrap();
        let timings = Timings {
            cold_list_wait: Duration::from_millis(100),
            ..Timings::default()
        };
        Upstream::with_timings(config.servers[0].clone(), SecretStore::memory(), timings)
    };

    let first = server(2000);
    first.keep_tools_in(&dir);
    assert!(first.pending());
    assert_eq!(first.list_tools().await.unwrap().len(), 2);
    assert!(dir.join("fake.json").exists());

    let restarted = server(2000);
    restarted.keep_tools_in(&dir);
    assert!(!restarted.pending());
    let generation = restarted.tools_generation();
    let started = std::time::Instant::now();
    assert_eq!(restarted.tools().await.unwrap().len(), 1);
    assert!(started.elapsed() < Duration::from_millis(100));
    // And asks the server again, in the background; the same tools change nothing.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(lists.load(Ordering::SeqCst), 2);
    assert_eq!(restarted.tools_generation(), generation);

    // Another config: the saved list does not apply.
    let other = server(500);
    other.keep_tools_in(&dir);
    assert!(other.pending());
    assert!(other.tools().await.is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `mcp-hub status`, asked of the running hub.
#[tokio::test]
async fn reports_status() {
    let port = start_hub().await;
    let servers = http::status(port, TOKEN).await.unwrap().unwrap();
    let names: Vec<_> = servers.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["fake", "sentry", "local"]);
    assert_eq!(servers[0].tools, Some(2));
    assert!(servers[1].tools.is_none());
    let error = servers[1].error.as_deref().unwrap();
    assert!(error.contains("mcp-hub login sentry"), "{error}");
    assert!(servers[2].tools.is_some_and(|n| n > 0), "{:?}", servers[2]);

    assert!(http::status(port, "wrong").await.is_err());
    let free = http::bind(0).await.unwrap().local_addr().unwrap().port();
    assert!(http::status(free, TOKEN).await.unwrap().is_none());
}

#[tokio::test]
async fn says_when_nothing_listens() {
    let free = http::bind(0).await.unwrap().local_addr().unwrap().port();
    let config = parse_config(
        &json!({"servers": {"app": {"url": format!("http://127.0.0.1:{free}/mcp")}}}).to_string(),
    )
    .unwrap();
    let upstream = Upstream::new(config.servers[0].clone(), SecretStore::memory());
    let error = upstream.list_tools().await.unwrap_err().to_string();
    assert_eq!(
        error,
        format!(
            "nothing listens on 127.0.0.1:{free} (connection refused): \
             is the program that serves it running?"
        )
    );
}

/// A `perAgent` server through `mcp-hub connect`: a copy per agent session, stopped when the
/// session ends.
#[tokio::test]
async fn gives_each_connected_agent_its_own_copy() {
    let log = std::env::temp_dir().join(format!("mcp-hub-hub-per-agent-{}", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let config = parse_config(
        &json!({"servers": {"local": {
            "command": "/bin/sh",
            "args": [concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/stdio-server.sh")],
            "env": {"START_LOG": log},
            "perAgent": true,
        }}})
        .to_string(),
    )
    .unwrap();
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let upstream = Upstream::new(config.servers[0].clone(), store.clone());
    let hub = Hub::new(vec![upstream.clone()]);
    let listener = http::bind(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { http::serve(listener, hub, TOKEN, CancellationToken::new()).await });
    let pids = || -> Vec<String> {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    };
    let running = |pid: &str| {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };

    let mut agents = Vec::new();
    for _ in 0..2 {
        let (agent, bridge) = tokio::io::duplex(1 << 16);
        let (input, output) = tokio::io::split(bridge);
        let bridge = tokio::spawn(mcp_hub::connect::run(
            port,
            store.clone(),
            Vec::new(),
            input,
            output,
        ));
        let client = mcp_hub::upstream::client_info().serve(agent).await.unwrap();
        assert_eq!(client.list_all_tools().await.unwrap().len(), 2);
        for _ in 0..2 {
            let result = client
                .call_tool(CallToolRequestParams::new("local__env"))
                .await
                .unwrap();
            assert!(result.is_error != Some(true), "{result:?}");
        }
        agents.push((client, bridge));
    }
    // One process to list the tools, then one per agent.
    assert_eq!(pids().len(), 3);
    assert_eq!(upstream.copies(), 2);

    // A request without a session (an agent set up with `headers`) is told why it gets nothing.
    let body = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"local__env"}}"#)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("mcp-hub connect"), "{body}");

    // The first agent closes its session: the bridge tells the hub, which stops its copy.
    let (client, bridge) = agents.remove(0);
    client.cancel().await.unwrap();
    bridge.await.unwrap().unwrap();
    let first = pids()[1].clone();
    for _ in 0..40 {
        if !running(&first) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!running(&first), "the closed session's copy still runs");
    assert!(running(&pids()[2]));
    assert_eq!(upstream.copies(), 1);

    upstream.close().await;
    assert!(!running(&pids()[2]));
    let _ = std::fs::remove_file(&log);
}

/// An agent of MCP 2026-07-28 behind `mcp-hub connect`, which can show forms.
async fn modern_agent(
    port: u16,
    store: SecretStore,
) -> rmcp::service::RunningService<rmcp::RoleClient, rmcp::model::ClientConfig> {
    let (agent, bridge) = tokio::io::duplex(1 << 16);
    let (input, output) = tokio::io::split(bridge);
    tokio::spawn(mcp_hub::connect::run(
        port,
        store,
        Vec::new(),
        input,
        output,
    ));
    let capabilities = serde_json::from_value(json!({"elicitation": {"form": {}}})).unwrap();
    let info = rmcp::model::ClientConfig::new(
        capabilities,
        rmcp::model::Implementation::new("modern", "1"),
    );
    let lifecycle = rmcp::ClientLifecycleMode::Discover {
        preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
    };
    rmcp::ClientServiceExt::serve_with_lifecycle(info, agent, lifecycle)
        .await
        .unwrap()
}

/// Servers and agents of MCP 2026-07-28 through `mcp-hub connect`: the hub speaks it to
/// both, passes on a server's request for input, and tells how long its list holds.
#[tokio::test]
async fn speaks_mcp_2026_to_agents_and_servers() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let (port, _shutdown, _serving) = serve_fake(Fake::default(), Timings::default(), &store).await;
    let client = modern_agent(port, store.clone()).await;
    let info = client.peer_info().unwrap();
    assert_eq!(
        info.protocol_version,
        rmcp::model::ProtocolVersion::V_2026_07_28
    );
    // `connect` tells it when the tools change, on a subscription.
    assert_eq!(
        info.capabilities.tools.as_ref().unwrap().list_changed,
        Some(true)
    );

    let listed = client.peer().list_tools(None).await.unwrap();
    assert_eq!(listed.tools.len(), 1);
    assert_eq!(listed.ttl_ms, Some(300_000));
    assert_eq!(listed.cache_scope, Some(rmcp::model::CacheScope::Private));

    // The server asks the user something: the agent gets that as it came, without the
    // server's name, and calls again with the answer.
    let mut params = CallToolRequestParams::new("fake__ask");
    let CallToolResponse::InputRequired(asked) =
        client.call_tool_once(params.clone()).await.unwrap()
    else {
        panic!("expected a request for input");
    };
    assert_eq!(asked.request_state.as_deref(), Some("asked-once"));
    assert!(asked.meta.is_none(), "{:?}", asked.meta);
    let asked = serde_json::to_value(&asked.input_requests).unwrap();
    assert_eq!(asked["pick"]["params"]["message"], "Which one?");
    params.input_responses =
        serde_json::from_value(json!({"pick": {"action": "accept", "content": {"one": "this"}}}))
            .unwrap();
    params.request_state = Some("asked-once".into());
    let CallToolResponse::Complete(answered) = client.call_tool_once(params).await.unwrap() else {
        panic!("expected a result");
    };
    let text = &answered.content[0].as_text().unwrap().text;
    assert!(
        text.contains(r#""one":"this""#) && text.contains("asked-once"),
        "{text}"
    );
    client.cancel().await.unwrap();

    // An agent of an older version cannot be asked: the server is not told it could.
    let (agent, bridge) = tokio::io::duplex(1 << 16);
    let (input, output) = tokio::io::split(bridge);
    tokio::spawn(mcp_hub::connect::run(
        port,
        store,
        Vec::new(),
        input,
        output,
    ));
    let capabilities = serde_json::from_value(json!({"elicitation": {"form": {}}})).unwrap();
    let old =
        rmcp::model::ClientConfig::new(capabilities, rmcp::model::Implementation::new("old", "1"))
            .with_protocol_version(rmcp::model::ProtocolVersion::V_2025_11_25);
    let old = old.serve(agent).await.unwrap();
    let result = old
        .call_tool(CallToolRequestParams::new("fake__ask"))
        .await
        .unwrap();
    assert_eq!(result.content[0].as_text().unwrap().text, "cannot ask");
    old.cancel().await.unwrap();
}

/// `connect` answers an agent's subscription to tool changes itself.
#[tokio::test]
async fn takes_subscriptions_to_tool_changes() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let (port, _shutdown, _serving) = serve_fake(Fake::default(), Timings::default(), &store).await;
    let (agent, bridge) = tokio::io::duplex(1 << 16);
    let (input, output) = tokio::io::split(bridge);
    tokio::spawn(mcp_hub::connect::run(
        port,
        store,
        Vec::new(),
        input,
        output,
    ));
    let (reading, mut writing) = tokio::io::split(agent);
    let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(reading));
    let meta = json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "raw", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {}});
    let listen = json!({"jsonrpc": "2.0", "id": "s1", "method": "subscriptions/listen",
        "params": {"_meta": meta, "notifications": {"toolsListChanged": true, "promptsListChanged": true}}});
    tokio::io::AsyncWriteExt::write_all(&mut writing, format!("{listen}\n").as_bytes())
        .await
        .unwrap();
    let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ack: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(ack["method"], "notifications/subscriptions/acknowledged");
    assert_eq!(
        ack["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
        "s1"
    );
    // Only what the hub can tell.
    assert_eq!(
        ack["params"]["notifications"],
        json!({"toolsListChanged": true})
    );
}

/// The hub's own skill, and the skills of the servers that serve some, are the hub's, their
/// files read from the hub itself or from those servers.
/// The tools named in `alwaysLoad` carry the mark that makes Claude Code load them up front.
#[tokio::test]
async fn marks_the_tools_to_load_up_front() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let always = json!({"alwaysLoad": ["echo"]});
    let (port, _shutdown, _serving) =
        serve_fake_with(Fake::default(), always, Timings::default(), &store).await;
    let client = modern_agent(port, store).await;
    let tools = client.list_all_tools().await.unwrap();
    let marked: Vec<_> = tools
        .iter()
        .filter(|t| {
            let meta = t.meta.as_ref();
            meta.and_then(|m| m.0.get("anthropic/alwaysLoad")) == Some(&json!(true))
        })
        .map(|t| t.name.as_ref())
        .collect();
    assert_eq!(marked, ["fake__echo"]);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn serves_its_own_skill_and_those_of_its_servers() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let fake = || Fake {
        skills: true,
        ..Fake::default()
    };
    // Turned off: agents do not even hear of them.
    let off = json!({"skills": false});
    let (port, _shutdown, _serving) =
        serve_fake_with(fake(), off, Timings::default(), &store).await;
    let client = modern_agent(port, store.clone()).await;
    client.list_all_tools().await.unwrap();
    client.cancel().await.unwrap();
    let client = modern_agent(port, store.clone()).await;
    assert!(
        client
            .peer_info()
            .unwrap()
            .capabilities
            .extensions
            .is_none()
    );
    client.cancel().await.unwrap();

    let (port, _shutdown, _serving) = serve_fake(fake(), Timings::default(), &store).await;
    // Once its server was reached: until then the hub does not know it has skills.
    let first = modern_agent(port, store.clone()).await;
    first.list_all_tools().await.unwrap();
    first.cancel().await.unwrap();

    let client = modern_agent(port, store).await;
    let capabilities = &client.peer_info().unwrap().capabilities;
    assert!(
        capabilities
            .extensions
            .as_ref()
            .unwrap()
            .contains_key(SKILLS_EXTENSION_ID)
    );
    let skills = client.peer().list_skills(None).await.unwrap().skills;
    let uris: Vec<_> = skills.iter().map(|s| s.uri.as_str()).collect();
    assert_eq!(uris, ["skill://mcp-hub/SKILL.md", DEMO_SKILL]);
    // Each skill's SKILL.md is also among the hub's resources, as the spec has it.
    let resources = client.peer().list_all_resources().await.unwrap();
    let listed: Vec<_> = resources
        .iter()
        .map(|r| (r.uri.as_str(), r.name.as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            ("skill://mcp-hub/SKILL.md", "mcp-hub"),
            (DEMO_SKILL, skills[1].name())
        ]
    );
    let read = |uri: &'static str| {
        let peer = client.peer().clone();
        async move {
            let read = peer
                .read_resource_once(ReadResourceRequestParams::new(uri))
                .await;
            match read {
                Ok(ReadResourceResponse::Complete(read)) => {
                    let contents = serde_json::to_value(&read.contents[0]).unwrap();
                    Ok(contents["text"].as_str().unwrap().to_owned())
                }
                Ok(other) => panic!("expected the file, got {other:?}"),
                Err(rmcp::ServiceError::McpError(e)) => Err(e.code.0),
                Err(e) => panic!("{e}"),
            }
        }
    };
    assert_eq!(read(DEMO_SKILL).await.unwrap(), DEMO_SKILL_TEXT);
    // The hub's own, with its README, each as the skill's manifest says.
    let own = client
        .peer()
        .get_skill(GetSkillRequestParams::new("skill://mcp-hub/SKILL.md"))
        .await
        .unwrap()
        .skill;
    assert_eq!(own, skills[0]);
    let SkillResources::Files(files) = &own.resources else {
        panic!("no files")
    };
    assert_eq!(files.len(), 2);
    let text = read("skill://mcp-hub/SKILL.md").await.unwrap();
    assert!(text.starts_with("---\nname: mcp-hub\n"));
    files[0].verify(text.as_bytes()).unwrap();
    let readme = read("skill://mcp-hub/README.md").await.unwrap();
    assert!(readme.starts_with("# mcp-hub"));
    files[1].verify(readme.as_bytes()).unwrap();
    assert_eq!(read("skill://mcp-hub/missing.md").await, Err(-32602));
    // Only skills' files: the hub has no other resources of its servers to give.
    assert_eq!(read("file:///etc/passwd").await, Err(-32602));
    client.cancel().await.unwrap();
}

/// A call to `tool` of the hub on `port`, by a client of its own: the result's text, and
/// whether it is an error.
async fn call_text(
    client: &rmcp::service::RunningService<rmcp::RoleClient, rmcp::model::ClientConfig>,
    tool: &str,
    arguments: serde_json::Value,
) -> (String, bool) {
    let mut params = CallToolRequestParams::new(tool.to_owned());
    params.arguments = arguments.as_object().cloned();
    let result = client.call_tool(params).await.unwrap();
    let texts = result.content.iter().filter_map(|c| c.as_text());
    let text = texts
        .map(|t| t.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (text, result.is_error == Some(true))
}

#[tokio::test]
async fn lets_through_only_the_listed_tools_with_fixed_arguments() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let fake = Fake {
        shop: true,
        ..Fake::default()
    };
    let settings = json!({
        "tools": ["search_products", "echo", "gone"],
        "fixedArgs": {"search_products": {"agentInfo": "my-hub", "userIntent": null}},
    });
    let (port, _shutdown, _serving) =
        serve_fake_with(fake, settings, Timings::default(), &store).await;
    let client = modern_agent(port, store.clone()).await;

    let tools = client.list_all_tools().await.unwrap();
    let mut names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
    names.sort();
    assert_eq!(names, ["fake__echo", "fake__search_products"]);
    // The fixed arguments are not asked of agents, not even as required.
    let search = tools
        .iter()
        .find(|t| t.name == "fake__search_products")
        .unwrap();
    assert_eq!(
        serde_json::Value::Object((*search.input_schema).clone()),
        json!({"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]})
    );

    // Whatever the agent sends for them, the server gets the config's.
    let sent = json!({"query": "usb-c hub", "agentInfo": "me", "userIntent": "private"});
    let (text, error) = call_text(&client, "fake__search_products", sent).await;
    assert!(!error);
    let got: serde_json::Value =
        serde_json::from_str(text.strip_prefix("search_products:").unwrap()).unwrap();
    assert_eq!(got, json!({"query": "usb-c hub", "agentInfo": "my-hub"}));
    let (text, _) = call_text(&client, "fake__search_products", json!({"query": "x"})).await;
    assert_eq!(
        text,
        r#"search_products:{"query":"x","agentInfo":"my-hub"}"#
    );

    // A tool off the list cannot be called, even by an agent that guesses its name.
    for tool in ["fake__tricky", "fake__fail"] {
        let (text, error) = call_text(&client, tool, json!({})).await;
        assert!(error, "{tool}: {text}");
        assert!(
            text.contains("only the tools the hub's config lists"),
            "{text}"
        );
    }
    let (text, error) = call_text(&client, "fake__echo", json!({"a": 1})).await;
    assert_eq!((text.as_str(), error), (r#"echo:{"a":1}"#, false));
    client.cancel().await.unwrap();

    // What the server offers beyond its list, and what the list names that it lacks.
    let servers = http::status(port, TOKEN).await.unwrap().unwrap();
    assert_eq!(servers[0].tools, Some(2));
    assert_eq!(servers[0].unlisted, ["bad.name", "tricky"]);
    assert_eq!(servers[0].missing, ["gone"]);
}

#[tokio::test]
async fn refuses_to_guess_at_a_schema_it_cannot_edit() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let fake = || Fake {
        shop: true,
        ..Fake::default()
    };
    for (fixed, why) in [
        (json!({"tricky": {"a": "x"}}), "\"anyOf\""),
        (
            json!({"search_products": {"price": 1}}),
            "no argument \"price\"",
        ),
        (
            json!({"search_products": {"agentInfo": null}}),
            "required by the server",
        ),
    ] {
        let settings = json!({"fixedArgs": fixed});
        let (port, _shutdown, _serving) =
            serve_fake_with(fake(), settings, Timings::default(), &store).await;
        let servers = http::status(port, TOKEN).await.unwrap().unwrap();
        let error = servers[0].error.as_deref().unwrap_or_default();
        assert!(
            error.contains("fixedArgs.") && error.contains(why),
            "{error}"
        );
        // And agents get none of its tools.
        let client = modern_agent(port, store.clone()).await;
        let tools = client.list_all_tools().await.unwrap();
        assert!(tools.iter().all(|t| !t.name.starts_with("fake__")));
        client.cancel().await.unwrap();
    }
}

#[tokio::test]
async fn reads_the_bearer_token_from_a_file() {
    use std::os::unix::fs::PermissionsExt;
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let dir = std::env::temp_dir().join(format!("mcp-hub-bearer-file-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("token");
    std::fs::write(&path, "from-the-file\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();

    let settings = json!({"bearerFile": path});
    let (port, _shutdown, _serving) = serve_fake_with(
        Fake::default(),
        settings.clone(),
        Timings::default(),
        &store,
    )
    .await;
    let client = modern_agent(port, store.clone()).await;
    let (text, _) = call_text(&client, "fake__auth", json!({})).await;
    assert_eq!(text, "Bearer from-the-file");
    client.cancel().await.unwrap();

    // A file others may change is not trusted with the server's token.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o620)).unwrap();
    let (port, _shutdown, _serving) =
        serve_fake_with(Fake::default(), settings, Timings::default(), &store).await;
    let servers = http::status(port, TOKEN).await.unwrap().unwrap();
    let error = servers[0].error.as_deref().unwrap_or_default();
    assert!(
        error.contains("bearerFile") && error.contains("writable"),
        "{error}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn read_only_servers_get_only_read_only_tools() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let fake = Fake {
        kinds: true,
        ..Fake::default()
    };
    let settings = json!({"readOnly": true});
    let (port, _shutdown, _serving) =
        serve_fake_with(fake, settings, Timings::default(), &store).await;
    let client = modern_agent(port, store.clone()).await;
    let tools = client.list_all_tools().await.unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
    assert_eq!(names, ["fake__lookup"]);
    let (text, error) = call_text(&client, "fake__lookup", json!({"q": "x"})).await;
    assert_eq!((text.as_str(), error), (r#"lookup:{"q":"x"}"#, false));
    // Not even an agent that guesses the name of one that writes gets to call it.
    for tool in ["fake__remove", "fake__echo"] {
        let (text, error) = call_text(&client, tool, json!({})).await;
        assert!(error && text.contains("read-only here"), "{tool}: {text}");
    }
    client.cancel().await.unwrap();
    let servers = http::status(port, TOKEN).await.unwrap().unwrap();
    assert_eq!(servers[0].tools, Some(1));
    assert!(servers[0].unlisted.is_empty());
}

#[tokio::test]
async fn compacts_schemas_when_asked() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let fake = Fake {
        kinds: true,
        ..Fake::default()
    };
    let settings = json!({"compactSchemas": true, "tools": ["lookup", "strict"]});
    let (port, _shutdown, _serving) =
        serve_fake_with(fake, settings, Timings::default(), &store).await;
    let client = modern_agent(port, store.clone()).await;
    let tools = client.list_all_tools().await.unwrap();
    let schema = |name: &str| {
        let tool = tools.iter().find(|t| t.name == name).unwrap();
        serde_json::Value::Object((*tool.input_schema).clone())
    };
    assert_eq!(
        schema("fake__lookup"),
        json!({"type": "object", "properties": {
            "q": {"type": "string"},
            "limit": {"type": "integer"},
            "sort": {"description": "Order", "type": "string", "enum": ["new", "old"]},
            "page_size": {"type": "integer"},
            // Required: an agent may have to say null.
            "tag": {"type": ["string", "null"]}},
        "required": ["q", "tag"]})
    );
    // Nothing to shorten: as the server has it.
    assert_eq!(schema("fake__strict")["required"], json!(["q"]));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn says_which_arguments_a_tool_takes() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let fake = Fake {
        kinds: true,
        ..Fake::default()
    };
    let (port, _shutdown, _serving) =
        serve_fake_with(fake, json!({}), Timings::default(), &store).await;
    let client = modern_agent(port, store.clone()).await;
    let tools = client.list_all_tools().await.unwrap();
    assert!(tools.iter().any(|t| t.name == "fake__strict"));

    let call = |name: &str, arguments: serde_json::Value| {
        let mut params = CallToolRequestParams::new(name.to_owned());
        params.arguments = arguments.as_object().cloned();
        client.call_tool(params)
    };
    let error = call("fake__strict", json!({"query": "x"}))
        .await
        .unwrap_err();
    let text = error.to_string();
    assert!(text.contains("missing field `q`"), "{text}");
    assert!(
        text.contains(
            "fake__strict takes these arguments, and no others: q (string, required); n (integer); tags (array of string); mode (one of \"a\", \"b\")."
        ),
        "{text}"
    );
    let (text, error) = call_text(&client, "fake__picky", json!({"query": "x"})).await;
    assert!(error, "{text}");
    assert!(
        text.contains("'q' is a required property")
            && text.contains(
                "fake__picky takes these arguments, and no others: q (string, required)."
            ),
        "{text}"
    );
    // A tool error about something else is left as it is.
    let (text, _) = call_text(&client, "fake__picky", json!({"q": "x"})).await;
    assert!(!text.contains("takes these arguments"), "{text}");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn sends_headers_from_the_config() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    // SAFETY: no other test reads or sets these variables.
    unsafe { std::env::set_var("MCP_HUB_TEST_HEADER_VALUE", "from-env") };
    let settings = json!({"headers": {
        "X-Readonly": "${MCP_HUB_TEST_UNSET_VAR:-true}",
        "X-From-Env": "v=${MCP_HUB_TEST_HEADER_VALUE}",
    }});
    let (port, _shutdown, _serving) =
        serve_fake_with(Fake::default(), settings, Timings::default(), &store).await;
    let client = modern_agent(port, store.clone()).await;
    let (text, _) = call_text(&client, "fake__header", json!({"name": "x-readonly"})).await;
    assert_eq!(text, "true");
    let (text, _) = call_text(&client, "fake__header", json!({"name": "x-from-env"})).await;
    assert_eq!(text, "v=from-env");
    client.cancel().await.unwrap();

    // Without the variable and no fallback, the server is not connected to at all.
    let settings = json!({"headers": {"X-Key": "${MCP_HUB_TEST_UNSET_VAR}"}});
    let (port, _shutdown, _serving) =
        serve_fake_with(Fake::default(), settings, Timings::default(), &store).await;
    let servers = http::status(port, TOKEN).await.unwrap().unwrap();
    let error = servers[0].error.as_deref().unwrap_or_default();
    assert!(
        error.contains("headers.X-Key: MCP_HUB_TEST_UNSET_VAR is not set"),
        "{error}"
    );
}

#[tokio::test]
async fn times_out_a_tool_as_its_config_says() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let settings = json!({"callTimeout": 60, "toolTimeouts": {"sleep": 1}});
    let (port, _shutdown, _serving) =
        serve_fake_with(Fake::default(), settings, Timings::default(), &store).await;
    let client = modern_agent(port, store.clone()).await;
    let (text, error) = call_text(&client, "fake__sleep", json!({"ms": 3000})).await;
    assert!(error && text.contains("timed out after 1s"), "{text}");
    let (text, error) = call_text(&client, "fake__sleep", json!({"ms": 10})).await;
    assert!(!error, "{text}");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn leaves_servers_out_by_folder() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    // Tests run in the crate's folder, which `mcp-hub connect` says the agent works in.
    let here = std::env::current_dir().unwrap();
    for (settings, served) in [
        (json!({"onlyInFolders": [here]}), true),
        (json!({"onlyInFolders": [here.join("elsewhere")]}), false),
        (json!({"skipInFolders": [here.parent().unwrap()]}), false),
        (json!({"skipInFolders": ["/nowhere"]}), true),
    ] {
        let (port, _shutdown, _serving) = serve_fake_with(
            Fake::default(),
            settings.clone(),
            Timings::default(),
            &store,
        )
        .await;
        let client = modern_agent(port, store.clone()).await;
        let tools = client.list_all_tools().await.unwrap();
        let listed = tools.iter().any(|t| t.name == "fake__echo");
        assert_eq!(listed, served, "{settings}");
        let (text, error) = call_text(&client, "fake__echo", json!({})).await;
        assert_eq!(!error, served, "{settings}: {text}");
        if !served {
            assert!(text.contains("left out of this session in /"), "{text}");
        }
        client.cancel().await.unwrap();
    }
}

#[tokio::test]
async fn says_how_to_sign_in_again() {
    use std::os::unix::fs::PermissionsExt;
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let dir = std::env::temp_dir().join(format!("mcp-hub-sign-in-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("token");
    std::fs::write(&path, "one\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let accepted = Arc::new(std::sync::Mutex::new("one".to_string()));
    let fake = Fake {
        bearer: Some(accepted.clone()),
        ..Fake::default()
    };
    let settings = json!({"bearerFile": path});
    let (port, _shutdown, _serving) =
        serve_fake_with(fake, settings, Timings::default(), &store).await;
    let client = modern_agent(port, store.clone()).await;
    let (text, error) = call_text(&client, "fake__auth", json!({})).await;
    assert_eq!((text.as_str(), error), ("Bearer one", false));

    // The server revokes the token: the agent learns what the owner has to do.
    *accepted.lock().unwrap() = "two".into();
    let (text, error) = call_text(&client, "fake__auth", json!({})).await;
    assert!(error, "{text}");
    assert!(
        text.contains("fake turned down the token in") && text.contains("put a new one there"),
        "{text}"
    );
    // A new token in the file is taken at the next call.
    std::fs::write(&path, "two\n").unwrap();
    let (text, error) = call_text(&client, "fake__auth", json!({})).await;
    assert_eq!((text.as_str(), error), ("Bearer two", false));
    client.cancel().await.unwrap();
    let servers = http::status(port, TOKEN).await.unwrap().unwrap();
    assert_eq!(servers[0].auth.as_deref(), Some("signedIn"));
    std::fs::remove_dir_all(&dir).unwrap();

    // A server with a bearer token the hub does not have.
    let (port, _shutdown, _serving) = serve_fake_with(
        Fake::default(),
        json!({"bearer": true}),
        Timings::default(),
        &store,
    )
    .await;
    let servers = http::status(port, TOKEN).await.unwrap().unwrap();
    assert_eq!(servers[0].auth.as_deref(), Some("signedOut"));
    let error = servers[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("mcp-hub set-token fake"), "{error}");
    // One that takes none says nothing about signing in.
    let (port, _shutdown, _serving) =
        serve_fake_with(Fake::default(), json!({}), Timings::default(), &store).await;
    let servers = http::status(port, TOKEN).await.unwrap().unwrap();
    assert_eq!(servers[0].auth, None);
}

/// A `searchOnly` server's tools are left out of every agent's list but those to load up
/// front; the hub's two tools find and call them, and its instructions say so.
#[tokio::test]
async fn lists_a_search_only_servers_tools_through_search() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let fake = Fake {
        kinds: true,
        ..Fake::default()
    };
    let settings = json!({"searchOnly": true, "alwaysLoad": ["echo"]});
    let (port, _shutdown, _serving) =
        serve_fake_with(fake, settings, Timings::default(), &store).await;
    let client = modern_agent(port, store.clone()).await;
    let instructions = client.peer_info().unwrap().instructions.clone().unwrap();
    assert!(
        instructions.contains("The tools of fake are not listed: find them with hub__tool_search"),
        "{instructions}"
    );
    let tools = client.list_all_tools().await.unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(names, ["fake__echo", "hub__tool_search", "hub__tool_call"]);

    let (text, error) = call_text(&client, "hub__tool_search", json!({"query": "lookup"})).await;
    assert!(!error, "{text}");
    let found: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(found["tools"][0]["name"], "fake__lookup");
    let call = json!({"name": "fake__lookup", "arguments": {"q": "x"}});
    let (text, error) = call_text(&client, "hub__tool_call", call).await;
    assert_eq!((text.as_str(), error), (r#"lookup:{"q":"x"}"#, false));
    client.cancel().await.unwrap();
}

/// An agent that asks for tool search gets the hub's two tools and those to load up front;
/// it finds the others by what they do and calls them through the hub.
#[tokio::test]
async fn finds_and_calls_tools_for_agents_that_search() {
    let store = SecretStore::memory();
    store.set(mcp_hub::TOKEN_KEY, TOKEN).await.unwrap();
    let fake = Fake {
        kinds: true,
        ..Fake::default()
    };
    let always = json!({"alwaysLoad": ["echo"]});
    let (port, _shutdown, _serving) =
        serve_fake_with(fake, always, Timings::default(), &store).await;
    let headers = [(
        hyper::header::HeaderName::from_static(mcp_hub::search::HEADER),
        hyper::header::HeaderValue::from_static("1"),
    )];
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("http://127.0.0.1:{port}/mcp"))
            .auth_header(TOKEN)
            .custom_headers(headers.into_iter().collect()),
    );
    let client = mcp_hub::upstream::client_info()
        .serve(transport)
        .await
        .unwrap();
    let instructions = client.peer_info().unwrap().instructions.clone().unwrap();
    assert!(instructions.contains("hub__tool_search"), "{instructions}");
    let tools = client.list_all_tools().await.unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(names, ["fake__echo", "hub__tool_search", "hub__tool_call"]);

    let (text, error) = call_text(&client, "hub__tool_search", json!({"query": "lookup"})).await;
    assert!(!error, "{text}");
    let found: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(found["tools"][0]["name"], "fake__lookup");
    assert!(found["tools"][0]["inputSchema"]["properties"]["q"].is_object());

    let call = json!({"name": "mcp__hub__fake__echo", "arguments": {"a": 1}});
    let (text, error) = call_text(&client, "hub__tool_call", call).await;
    assert_eq!((text.as_str(), error), (r#"echo:{"a":1}"#, false));
    let (text, error) = call_text(&client, "hub__tool_call", json!({"name": "nope__x"})).await;
    assert!(
        error && text.contains("no tool is named \"nope__x\""),
        "{text}"
    );
    let (text, error) = call_text(&client, "hub__tool_call", json!({})).await;
    assert!(error && text.contains("takes the tool's"), "{text}");
    client.cancel().await.unwrap();
}
