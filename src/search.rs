//! Tool search: for an agent that asks for it, the hub lists two tools of its own instead of
//! every server's, one to find tools by what they do and one to call what it found. The agent
//! then reads only the definitions it needs.

use rmcp::model::{JsonObject, Tool};
use serde_json::{Value, json};

use crate::hub::SEP;

/// Request header an agent sends to get tool search instead of the full list: "1".
/// `mcp-hub connect` and `mcp-hub headers` send it when [`ENV`] is set.
pub const HEADER: &str = "x-mcp-hub-tool-search";

/// Environment variable that has `mcp-hub connect` and `mcp-hub headers` ask for tool search.
pub const ENV: &str = "MCP_HUB_TOOL_SEARCH";

pub const SEARCH: &str = "hub__tool_search";
pub const CALL: &str = "hub__tool_call";

/// Most tools one search returns.
const MAX_LIMIT: usize = 25;
const DEFAULT_LIMIT: usize = 10;

/// Characters of definitions one search returns in full. A tool past it is named, with its
/// description, for the agent to search for by name.
const BUDGET: usize = 8000;

/// Whether a request's headers ask for tool search.
pub fn asked(headers: &hyper::HeaderMap) -> bool {
    let value = headers.get(HEADER).and_then(|v| v.to_str().ok());
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

pub fn search_tool() -> Tool {
    serde_json::from_value(json!({
        "name": SEARCH,
        "description": format!(
            "Find the tools of mcp-hub's servers by what they do, and get their full \
             definitions. Call one with {CALL}. Search by words (\"create issue\", \
             \"dns block\") or by a tool's exact name (\"server{SEP}tool\")."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Words the tool's name or description has, or its exact name."},
                "server": {"type": "string", "description": "Only this server's tools."},
                "limit": {"type": "integer", "description": "At most this many tools (10 unless given, 25 at most)."}
            },
            "required": ["query"]
        },
        "annotations": {"readOnlyHint": true}
    }))
    .expect("a valid tool")
}

pub fn call_tool() -> Tool {
    serde_json::from_value(json!({
        "name": CALL,
        "description": format!(
            "Call a tool of mcp-hub's servers that {SEARCH} found, by its name, with the \
             arguments its definition takes."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "The tool's name, as \"server__tool\"."},
                "arguments": {"type": "object", "description": "The tool's arguments."}
            },
            "required": ["name"]
        }
    }))
    .expect("a valid tool")
}

/// The words of `text`, lowercased: what is between spaces, underscores, dashes and dots.
fn words(text: &str) -> Vec<String> {
    let text = text.to_lowercase();
    let parts = text.split(|c: char| !c.is_alphanumeric());
    parts.filter(|w| !w.is_empty()).map(str::to_owned).collect()
}

/// How well `tool` answers `query`: 100 for its exact name, then 3 for each word of the query
/// in its name and 1 for each in its description. 0 if none is.
fn score(tool: &Tool, query: &str, terms: &[String]) -> usize {
    let name = tool.name.to_lowercase();
    let own = name.split_once(SEP).map_or(name.as_str(), |(_, own)| own);
    let query = query.trim().to_lowercase();
    let mut score = 0;
    if name == query || own == query {
        score += 100;
    }
    let description = tool
        .description
        .as_deref()
        .unwrap_or_default()
        .to_lowercase();
    for term in terms {
        if name.contains(term.as_str()) {
            score += 3;
        } else if description.contains(term.as_str()) {
            score += 1;
        }
    }
    score
}

/// `name` as the hub knows it: agents put a prefix of their own before the hub's names
/// ("mcp__hub__"), which is dropped if what follows is a name the hub `knows`.
pub fn hub_name(name: &str, knows: impl Fn(&str) -> bool) -> &str {
    let name = name.trim();
    if knows(name) {
        return name;
    }
    let mut at = 0;
    while let Some(found) = name[at..].find(SEP) {
        let rest = &name[at + found + SEP.len()..];
        if knows(rest) {
            return rest;
        }
        at += found + SEP.len();
    }
    name
}

/// The answer to a search of `tools` with `arguments`, as JSON text: the tools that match,
/// best first, in full as long as they fit in [`BUDGET`], then by name and description.
pub fn search(tools: &[Tool], arguments: Option<&JsonObject>) -> String {
    let get = |key| arguments.and_then(|a| a.get(key));
    let query = get("query").and_then(Value::as_str).unwrap_or_default();
    let query = hub_name(query, |name| tools.iter().any(|t| t.name == name));
    let server = get("server").and_then(Value::as_str).map(str::trim);
    let limit = get("limit").and_then(Value::as_u64).map(|n| n as usize);
    let limit = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let servers = || {
        let mut names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t.name.split_once(SEP).map(|(s, _)| s))
            .collect();
        names.dedup();
        names.join(", ")
    };
    let in_server = |tool: &&Tool| {
        server.is_none_or(|s| tool.name.split_once(SEP).is_some_and(|(of, _)| of == s))
    };
    let terms = words(query);
    if terms.is_empty() && server.is_none() {
        return format!(
            "Give some words the tool's name or description has. The servers are: {}.",
            servers()
        );
    }
    let mut found: Vec<(usize, &Tool)> = tools
        .iter()
        .filter(in_server)
        .map(|tool| (score(tool, query, &terms), tool))
        // With only a server, every tool of it.
        .filter(|(score, _)| *score > 0 || terms.is_empty())
        .collect();
    found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    let total = found.len();
    found.truncate(limit);
    if found.is_empty() {
        let within = server.map(|s| format!(" of {s}")).unwrap_or_default();
        return format!(
            "No tool{within} matches \"{query}\". Try other words, or fewer. The servers are: {}.",
            servers()
        );
    }
    let (mut full, mut brief, mut used) = (Vec::new(), Vec::new(), 0);
    for (_, tool) in found {
        let mut definition = json!({
            "name": tool.name,
            "description": tool.description,
            "inputSchema": tool.input_schema,
        });
        if let Some(annotations) = &tool.annotations {
            definition["annotations"] = json!(annotations);
        }
        let size = definition.to_string().len();
        if full.is_empty() || used + size <= BUDGET {
            used += size;
            full.push(definition);
        } else {
            brief.push(json!({"name": tool.name, "description": tool.description}));
        }
    }
    let mut answer = json!({
        "call": format!("{CALL} with {{\"name\": \"<name>\", \"arguments\": {{...}}}}"),
        "tools": full,
    });
    if !brief.is_empty() {
        answer["notShownInFull"] = Value::Array(brief);
        answer["toSeeThose"] = "search for one by its exact name".into();
    }
    if total > limit {
        answer["moreMatches"] = (total - limit).into();
    }
    answer.to_string()
}

/// The tool and the arguments a call of [`CALL`] names, or what is wrong with it.
pub fn unwrap_call(
    arguments: Option<&JsonObject>,
    knows: impl Fn(&str) -> bool,
) -> Result<(String, Option<JsonObject>), String> {
    let name = arguments
        .and_then(|a| a.get("name"))
        .and_then(Value::as_str);
    let Some(name) = name.filter(|n| !n.trim().is_empty()) else {
        return Err(format!(
            "mcp-hub: {CALL} takes the tool's \"name\", as {SEARCH} gives it, and its \"arguments\"."
        ));
    };
    let name = hub_name(name, knows);
    if name == CALL {
        return Err(format!("mcp-hub: {CALL} cannot call itself."));
    }
    let given = arguments.and_then(|a| a.get("arguments"));
    let given = match given {
        None | Some(Value::Null) => None,
        Some(Value::Object(object)) => Some(object.clone()),
        // Some agents send the arguments as JSON text.
        Some(Value::String(text)) => match serde_json::from_str(text) {
            Ok(Value::Object(object)) => Some(object),
            _ => {
                return Err(format!(
                    "mcp-hub: the \"arguments\" of {CALL} are to be an object."
                ));
            }
        },
        Some(_) => {
            return Err(format!(
                "mcp-hub: the \"arguments\" of {CALL} are to be an object."
            ));
        }
    };
    Ok((name.to_owned(), given))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, description: &str) -> Tool {
        serde_json::from_value(json!({
            "name": name,
            "description": description,
            "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}}
        }))
        .unwrap()
    }

    fn tools() -> Vec<Tool> {
        vec![
            tool("pepper__add_note", "Add a note to the owner's notes"),
            tool("pepper__search_notes", "Search the notes"),
            tool("sentry__create_issue", "Create an issue note in Sentry"),
            tool("friday__dns_block", "Block a domain in AdGuard"),
        ]
    }

    fn args(value: Value) -> JsonObject {
        value.as_object().unwrap().clone()
    }

    fn names(answer: &str) -> Vec<String> {
        let answer: Value = serde_json::from_str(answer).unwrap();
        let tools = answer["tools"].as_array().unwrap();
        tools
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn finds_tools_by_name_and_description() {
        let tools = tools();
        let found = search(&tools, Some(&args(json!({"query": "note"}))));
        // In the name first, then in the description.
        assert_eq!(
            names(&found),
            [
                "pepper__add_note",
                "pepper__search_notes",
                "sentry__create_issue"
            ]
        );
        let found = search(
            &tools,
            Some(&args(json!({"query": "mcp__hub__friday__dns_block"}))),
        );
        assert_eq!(names(&found), ["friday__dns_block"]);
        let found = search(&tools, Some(&args(json!({"query": "add_note"}))));
        assert_eq!(names(&found)[0], "pepper__add_note");
        let found = search(
            &tools,
            Some(&args(json!({"query": "", "server": "pepper"}))),
        );
        assert_eq!(names(&found), ["pepper__add_note", "pepper__search_notes"]);
        let found = search(&tools, Some(&args(json!({"query": "note", "limit": 1}))));
        assert!(found.contains("\"moreMatches\":2"), "{found}");
        let none = search(&tools, Some(&args(json!({"query": "weather"}))));
        assert!(none.contains("No tool matches") && none.contains("pepper, sentry, friday"));
        assert!(search(&tools, None).starts_with("Give some words"));
    }

    #[test]
    fn keeps_to_its_budget() {
        let long = "x".repeat(3000);
        let tools: Vec<_> = (0..5).map(|n| tool(&format!("s__t{n}"), &long)).collect();
        let found = search(&tools, Some(&args(json!({"query": "", "server": "s"}))));
        let answer: Value = serde_json::from_str(&found).unwrap();
        assert_eq!(answer["tools"].as_array().unwrap().len(), 2);
        assert_eq!(answer["notShownInFull"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn unwraps_calls() {
        let tools = tools();
        let knows = |name: &str| name == CALL || tools.iter().any(|t| t.name == name);
        let call = |v| unwrap_call(Some(&args(v)), knows);
        let (name, given) =
            call(json!({"name": "mcp__hub__pepper__add_note", "arguments": {"q": "x"}})).unwrap();
        assert_eq!(name, "pepper__add_note");
        assert_eq!(given.unwrap()["q"], "x");
        let (_, given) =
            call(json!({"name": "pepper__add_note", "arguments": "{\"q\":1}"})).unwrap();
        assert_eq!(given.unwrap()["q"], 1);
        assert_eq!(call(json!({"name": "pepper__add_note"})).unwrap().1, None);
        assert!(call(json!({})).unwrap_err().contains("takes the tool's"));
        assert!(call(json!({"name": CALL})).unwrap_err().contains("itself"));
        assert!(call(json!({"name": "pepper__add_note", "arguments": 3})).is_err());
        assert!(asked(
            &[(HEADER.parse().unwrap(), "1".parse().unwrap())]
                .into_iter()
                .collect()
        ));
    }
}
