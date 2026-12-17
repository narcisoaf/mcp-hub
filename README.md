# mcp-hub

Personal MCP proxy: one URL (`http://127.0.0.1:3050/mcp`) for Claude Code, Codex
and Cursor, fanning out to several upstream MCP servers: remote ones over HTTP
and local ones the hub starts as stdio processes. You log in to each
upstream once, in the hub, and every agent gets all of their tools through a
single connection. Tools appear as `<server>__<tool>`, e.g. `sentry__search_issues`.

A single Rust binary built on the official MCP Rust SDK
([`rmcp`](https://github.com/modelcontextprotocol/rust-sdk)). Deliberately small:
no dashboard, no admin API, no runtime reconfiguration.
It speaks MCP 2026-07-28 and the versions before it, to agents and to servers
alike (see [MCP versions](#mcp-versions)).
Stateless towards the agents, and it passes upstream results through without
re-validating them, so memory stays flat: about 15 MB at start and about 30 MB
with 170 tools (half a megabyte of JSON) cached, however many agents ask for
them. Stdio servers are processes of their own on top, stopped while unused.

Runs on Linux (GNOME keyring, systemd) and macOS (Keychain, launchd). Each
machine is independent: only the code is shared through this repo. The config,
upstream logins and the hub's own token live on that machine alone.

## 1. Install

On Linux a GNOME keyring (or another Secret Service) must be running, as on a
normal desktop session.

### One-line install (Linux x86_64, macOS)

    curl -fsSL https://raw.githubusercontent.com/narcisoaf/mcp-hub/main/install.sh | sh

[`install.sh`](install.sh) downloads the latest release for your platform,
verifies its SHA-256 checksum, installs the binary to `~/.local/bin/mcp-hub`,
creates an empty config and the hub token if missing, and starts the service.
No Rust needed; the macOS build is a universal binary (Apple Silicon and Intel).
Update later with `mcp-hub update` (or run the same command again); pin a
version with `curl -fsSL .../install.sh | MCP_HUB_VERSION=0.1.0 sh`. Your config and keyring
entries are never touched. Add `~/.local/bin` to your `PATH` to run `mcp-hub`
directly (the rest of this README assumes it).

Prefer to look first? Download the archive from the
[Releases](https://github.com/narcisoaf/mcp-hub/releases) page, unpack it and run its
`./install-service.sh` yourself.

### From source

Needs Rust (stable, 1.88+): `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`.

    git clone https://github.com/narcisoaf/mcp-hub ~/Code/mcp-hub
    cd ~/Code/mcp-hub
    mkdir -p ~/.config/mcp-hub
    [ -f ~/.config/mcp-hub/config.json ] || cp config.example.json ~/.config/mcp-hub/config.json
    bin/install-service.sh             # builds, installs ~/.cargo/bin/mcp-hub, starts the service
    mcp-hub token

Re-run `bin/install-service.sh` after `git pull` to rebuild and restart.

### Either way

`install-service.sh` creates the hub token if missing, sets up a systemd user
unit (Linux) or a launchd agent (macOS) that starts the hub now and at every
login, and checks that the hub answers. If it does not, it says so and prints
the command that starts it. Check at any time with:

    mcp-hub check              # or: curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:3050/mcp (401 = running)

**macOS:** the first time `mcp-hub` reads the Keychain, macOS asks for your
password to let it: click *Always Allow* (pressing Return allows it only that
once, and the hub asks again when it starts). All of mcp-hub's secrets are in a
single Keychain item, so it asks once, and then not again until the next
update: to the Keychain each new build is a new program (see below). (Versions
up to 0.4 kept one item per secret: the first time 0.5 or later needs one of
those, macOS asks for it one last time while it moves into the single item.)

### Signing on macOS

Release binaries for macOS are signed with mcp-hub's own certificate,
`mcp-hub release` (check with `codesign -dvv ~/.local/bin/mcp-hub`). It is
self-signed, not issued by Apple. It does not make macOS trust the binary any
more (installed with `install.sh` it needs no trust), but it gives every release
the same identity, so the permissions you give mcp-hub in *System Settings →
Privacy & Security* (such as *Developer Tools*) stay after an update.

It does not stop the Keychain from asking after each update: without a Team ID,
which only a certificate from Apple's paid developer program has, the Keychain
ties *Always Allow* to the exact build.

## 2. Connect your agents

The hub listens at `http://127.0.0.1:3050/mcp` and wants its token on every
request (`Authorization: Bearer <token>`). So that the token does not have to
sit in each agent's config file, `mcp-hub` hands it over itself, read from the
keyring:

- `mcp-hub connect` is a small stdio MCP server that forwards everything to the
  running hub (Claude Code, Codex, Cursor, Claude Desktop). It also tells the
  agent when the hub's tools change (`notifications/tools/list_changed`), as when
  a slow server comes up after the agent first asked: an agent of MCP 2026-07-28
  on the subscription it opens for that (`subscriptions/listen`), which
  `connect` answers itself.
- `mcp-hub headers` prints the headers as JSON, for agents that talk HTTP and can
  run a command to get them (Claude Code also can).

Register the hub once per agent; servers you add to the hub later show up
without touching the agents again. The commands below write the full path of
`mcp-hub` into the agent's config, since agents are not always started with your
shell's `PATH`.

### Claude Code

    claude mcp add --scope user hub -- "$(command -v mcp-hub)" connect

`--scope user` makes it available in every project (stored in `~/.claude.json`).
Talking HTTP to the hub directly also works, but then Claude Code does not hear
when tools arrive late (as just after the hub restarts):

    claude mcp add-json --scope user hub \
      "{\"type\":\"http\",\"url\":\"http://127.0.0.1:3050/mcp\",\"headersHelper\":\"$(command -v mcp-hub) headers\"}"

To switch, `claude mcp remove --scope user hub` first.

Check with `claude mcp list` or `/mcp` inside a session. Tools are named
`mcp__hub__<server>__<tool>`.

### Codex

    codex mcp add hub -- "$(command -v mcp-hub)" connect

which writes this to `~/.codex/config.toml`:

    [mcp_servers.hub]
    command = "/home/you/.local/bin/mcp-hub"
    args = ["connect"]

Check with `codex mcp list`.

### Cursor

Add to `~/.cursor/mcp.json` (global, all projects); create the file if missing:

    {
      "mcpServers": {
        "hub": {
          "command": "/home/you/.local/bin/mcp-hub",
          "args": ["connect"]
        }
      }
    }

If the file already has other servers, add only the `"hub"` entry inside
`mcpServers`. Then open Cursor Settings → MCP (Tools & Integrations) and check
that `hub` is enabled and lists its tools.

### Claude Desktop

Add to `~/Library/Application Support/Claude/claude_desktop_config.json` (macOS;
`Settings → Developer → Edit Config` opens it), then restart Claude Desktop:

    {
      "mcpServers": {
        "hub": {
          "command": "/Users/you/.local/bin/mcp-hub",
          "args": ["connect"]
        }
      }
    }

It replaces a `mcp-remote` entry with the token in it (`npx mcp-remote
http://127.0.0.1:3050/mcp --header ...`), if you had one.

### Any other agent

Give it `mcp-hub connect` as a stdio server. If it only speaks HTTP, give it the
URL and the header `Authorization: Bearer <token>`, with the output of
`mcp-hub token` for `<token>`; that copy of the token is then yours to update.

### Rotating the token

    mcp-hub token --rotate

The running hub takes the new token at once and turns the old one down from the
moment the command returns; no restart. Agents set up as above need no change:
`connect` reads the new token by itself, and Claude Code asks `headers` again
when a session starts. Only a config that holds the token itself has to be
edited. (A hub older than 0.5 cannot take a new token while running: the command
then says to restart it.)

### Upgrading from 0.3

Up to 0.3 the agents' configs held the token itself. To move to `connect` and
`headers`:

1. `mcp-hub update`.
2. Set up each agent as above, replacing its old `hub` entry: Claude Code,
   Codex, Cursor, Claude Desktop, and any other that has the hub's URL with an
   `Authorization` header.
3. `mcp-hub token --rotate`, so that the copies of the token left in old configs
   and their backups stop working.

## 3. Add upstream servers

Edit `~/.config/mcp-hub/config.json` and add an entry under `servers`
(name: `a-z`, `0-9`, `-`):

    {
      "port": 3050,
      "loginPort": 3051,
      "servers": {
        "sentry": {
          "url": "https://mcp.sentry.dev/mcp",
          "description": "Sentry error monitoring: issues, events, stack traces, releases",
          "oauth": {}
        },
        "cloudflare": {
          "url": "https://mcp.cloudflare.com/mcp",
          "description": "Cloudflare API: Workers, R2, DNS, zones and docs",
          "bearer": true
        }
      }
    }

Each server is either a `url` (an HTTP server, below) or a `command` (a local
stdio server, see [Local (stdio) servers](#local-stdio-servers)).

**Servers your agents already have.** `mcp-hub import` reads the MCP servers set
up in Claude Code (`~/.claude.json`, also the ones of each project), Claude
Desktop, Cursor, Windsurf, Gemini CLI, VS Code and Codex, and shows them as
entries for the hub's config, leaving out the hub itself and the servers the
hub has. Nothing changes until you run `mcp-hub import --write` (or
`mcp-hub import --write <name> ...` for some of them), which adds them to the
config and keeps the old one as `config.json.bak`. Secrets never go in the
config: an environment variable that holds one becomes a `secretEnv` and a
bearer token `"bearer": true`, both stored in the keyring by the import; another
header that holds one becomes `${VAR}`, for you to set where the hub runs. A
server one project of Claude Code has gets `onlyInFolders` with that project.
Check each entry, add a `description`, restart the hub, and take the servers
out of the agents' configs.

- `url`: `https`, or `http` on loopback (`127.0.0.1`, `localhost`) only.
- `description`: agents see it in the hub's MCP instructions and use it to
  decide when to look for that server's tools. Keep it short and concrete: at
  most 300 characters. Claude Code reads only the first 4,096 characters of the
  instructions, and `mcp-hub status` warns when all the descriptions together
  pass that.
- Authentication, one of:
  - `"oauth": {}` for servers with OAuth (discovery plus dynamic client
    registration, as most hosted MCP servers do). Then log in:
    `mcp-hub login <name>`, which opens your browser. On a machine you reach
    over SSH, `mcp-hub login <name> --paste` prints the link to open in a
    browser anywhere; after you sign in that browser lands on a
    `http://127.0.0.1:3051/callback?...` page that does not load, and you paste
    its address back into the terminal. See [Signing in](#signing-in).
  - `"oauth": { "clientId": "http://127.0.0.1:3051/" }` for Home Assistant, which
    has no registration endpoint and uses a fixed IndieAuth client id.
  - `"oauth": { "scope": "..." }` to request specific scopes instead of the
    ones the server advertises.
  - `"bearer": true` for servers that take a static token (GitHub, Cloudflare API
    tokens). Store it with `mcp-hub set-token <name>` (input hidden).
    For GitHub use a fine-grained personal access token limited to the repos and
    permissions you want agents to have.
  - `"bearerFile": "/abs/path"` for a static token kept in a file of its own,
    which the hub reads on every new connection and never copies (another
    program may rotate it). The file must not be writable by anyone but its
    owner (0600 or 0640; a world-readable one gets a warning); a trailing newline
    is not part of the token.
  - neither, for servers that need no authentication.
- `idleTimeout`: optional, in seconds; close the session with the server after
  that long without a tool call (the next call opens a new one). Off by default:
  an open session costs the hub nothing. See [Local (stdio) servers](#local-stdio-servers),
  where it matters.
- `maxDescription`: optional, in characters, default 2000; `0` for no limit.
  See [Long descriptions](#long-descriptions). Also accepted at the top level of
  the config, next to `port`, as the default for every server.
- `maxResult`: optional, in characters, default 40000; `0` for no limit.
  `compactResults`: optional, `true` to drop empty fields from results. See
  [Large results](#large-results). Both are also accepted at the top level.
- `skipWhenEnv`: optional, the name of an environment variable. An agent started
  with that variable set does not get this server: it is not in its tool list
  or in the instructions, and a call to it is refused with a note. For a server
  whose application also gives its own agents the same tools directly, where
  the hub's copies would be duplicates the agent can pick by mistake. T3 Code
  is one: it sets `T3CODE_THREAD_ID` for the agents it runs, so
  `"skipWhenEnv": "T3CODE_THREAD_ID"` on the `t3code` server keeps its tools
  for agents started anywhere else. It is `mcp-hub connect` and
  `mcp-hub headers` that look at the variable, so this needs the agent set up
  as in step 2; Codex passes a stdio server only the variables listed in its
  entry, so add `env_vars = ["T3CODE_THREAD_ID"]` to `[mcp_servers.hub]`.
- `folderArgument`: optional, the name of a parameter in which this server's
  tools take the folder the agent works in, as `"folderArgument": "cwd"` for a
  server whose tools work on the agent's project. MCP's roots, the protocol's old way to say it, are
  deprecated since 2026-07-28 in favour of a tool parameter, and a server the
  hub starts once for all agents cannot see their folders. With this the hub
  fills the parameter in itself, from the working directory of the agent's
  `mcp-hub connect` (the folder the agent was started in), and leaves it out of
  the tools it lists: the agent neither reads it in every tool nor writes its
  path in every call. A call that names a folder itself keeps it. An agent set
  up with `headers` says no folder, so it gets the parameter listed as the server
  has it. Subagents share their agent's `connect`, hence its folder.
- `alwaysLoad`: optional, a list of this server's tools, by their own names, that
  agents with tool search load up front instead of looking for them
  (`"alwaysLoad": ["read", "search"]`). The hub marks them with
  `_meta["anthropic/alwaysLoad"]`, which Claude Code reads. That saves the
  search in a session that calls them, but every session then carries their
  definitions on every turn: worth it for tools that most sessions call.
  `mcp-hub stats` says what share of sessions called each server.
- `skills`: optional, `false` to keep the server's skills, if it serves some,
  from agents. Also accepted at the top level, where `false` turns off the
  hub's own skill too and is every server's default. See [Skills](#skills).
- `tools`: optional, the only tools of this server agents get, by their own
  exact names (`"tools": ["search_products"]`). The others are neither listed
  nor callable: a call to one, even by an agent that guesses its name, is
  refused with a note. A tool the server adds later stays out until you list
  it, and `mcp-hub status` names the tools a server offers beyond its list, and
  those its list names that it does not offer. Without `tools` every tool gets
  through. It does not limit the server's skills: give it `"skills": false` for
  that. `alwaysLoad` and `fixedArgs` may only name listed tools.
- `fixedArgs`: optional, by tool (its own name), arguments the hub sets on every
  call: `"fixedArgs": {"search_products": {"agentInfo": "my-hub", "userIntent": null}}`.
  Each is taken out of the tool's input schema (and its `required`), so agents
  neither see nor fill it, and whatever an agent sends for it is replaced. A
  value may be any JSON; `null` means the argument is removed from every call
  instead, so a literal `null` cannot be sent. The hub only edits a schema's
  top-level `properties`: a tool whose schema has `$ref`, `anyOf`, `oneOf`,
  `allOf`, `not`, `if`/`then`/`else`, `dependencies`, `dependentRequired`,
  `dependentSchemas` or `patternProperties` at the top, that has no such
  argument, or that requires one set to `null`, makes the server fail to list
  its tools (`mcp-hub status` says why) rather than ask agents for something
  the hub then overrides. An argument may not be both fixed and the
  `folderArgument`.
- `callTimeout`: optional, in seconds, how long a tool call may take, 300 by
  default. `toolTimeouts`: optional, by tool (its own name), a time of its own
  for some, as `"toolTimeouts": {"crawl": 900, "status": 10}`. A call past its
  time ends with a note saying so (and a stdio server that then does not answer
  a ping is restarted, as below). `callTimeout` is also accepted at the top
  level, as every server's default.
- `headers`: optional, for a `url` server, HTTP headers to send it on every
  request, as `"headers": {"X-Org": "acme", "X-Api-Key": "${ACME_KEY}"}`. A value
  may take environment variables of the hub's, `${VAR}` or `${VAR:-fallback}`,
  filled in each time the hub connects, so the secret stays out of the config
  (a `$` without `{` is just a `$`, and `$${` is a literal `${`). Headers the protocol itself sets
  (`Accept`, `Content-Type`, `Mcp-Session-Id`, `Mcp-Protocol-Version` and the
  like) cannot be given, nor `Authorization` together with `oauth`, `bearer`
  or `bearerFile`.
- `readOnly`: optional, `true` to give agents only the tools the server marks
  read-only (`readOnlyHint`). The others are neither listed nor callable, as
  with `tools`; a tool the server does not mark either way is left out too.
  For a server whose reads you want everywhere and whose writes you do not.
- `searchOnly`: optional, `true` to leave the server's tools out of what agents
  list, while they stay callable: agents find them with `hub__tool_search` and
  call them with `hub__tool_call` (see [Tool search](#tool-search)), which the
  hub then lists, and its instructions name the server and say how. The tools
  of `alwaysLoad` are still listed. For a server with many tools that few
  sessions use: each session no longer carries their names, and nothing is lost.
- `onlyInFolders`, `skipInFolders`: optional, lists of folders (absolute, or
  starting with `~/`). With `onlyInFolders`, only agents working in one of
  those folders or below get the server; with `skipInFolders`, agents working
  there do not. The folder is that of the agent's `mcp-hub connect`, as for
  `folderArgument`: an agent set up with `headers` says none, so it gets no
  server with `onlyInFolders`. One or the other, not both. A server left out
  is out of the tool list and the instructions, and a call to it is refused
  with a note saying why.
- `compactSchemas`: optional, `true` to send agents shorter tool definitions:
  the hub drops what says nothing in an input schema (`$schema`, a `title` that
  only repeats the parameter's name, `"default": null` and the `null` choices
  of optional parameters, which an agent leaves out anyway). Python servers
  built on Pydantic gain the most. Also accepted at the top level. `mcp-hub
  stats` counts the definitions it shortened.

Then restart the hub and check it:

    mcp-hub status                     # tools, skills and MCP version per server, or what is wrong

Agents pick up the new tools on their next session (Claude Code: `/mcp` →
reconnect; Cursor: toggle the server in settings).

The hub keeps each server's tool list in memory and answers agents from that
copy, so an agent connecting does not wait for the upstreams. A copy older than
5 minutes is still served, and refreshed in the background for the next agent:
a tool an upstream just added can take one more reconnect to show up. The copy
is also refreshed when a server announces that its tools changed
(`notifications/tools/list_changed`) and whenever a local server starts. Only
right after the hub starts are the upstreams asked directly, each for at most
5 seconds; a slower one is left out of that first list and appears in the next.

### MCP versions

The hub speaks MCP 2026-07-28, the current revision, and the ones before it
(back to 2024-11-05), to agents and to servers. `mcp-hub status` shows which
version each server speaks.

- **Servers.** The hub first asks a server which versions it speaks
  (`server/discover`, new in 2026-07-28). One that answers with an error, or not
  within 10 seconds, is connected to the old way (`initialize`). Which servers
  those are is remembered, also across restarts (with their saved tool lists),
  so that is asked once; it is asked again if connecting the old way fails.
  Connecting the old way, the hub still offers 2026-07-28, and some servers take
  it: a relay that cannot answer `server/discover` before it knows its
  project, for one, then speaks 2026-07-28 in every request.
- **Agents.** Each picks its version. Claude Code (2.1.331) speaks 2026-07-28,
  Codex (0.172) 2025-06-18. `mcp-hub connect` sends the HTTP headers that
  2026-07-28 asks of a client (`MCP-Protocol-Version`, `Mcp-Method`,
  `Mcp-Name`), taken from each message.
- **Questions for the user.** In 2026-07-28 a tool may answer that it needs
  input first ("input required"): a form for the user, a reply from the agent's
  model, or its folders. The agent gets them, then calls the tool again with the
  answers. Between an agent and a server that both speak 2026-07-28, the hub
  passes that on, and tells the server what the agent says it can do
  (`elicitation`, `sampling`, `roots`). A tool that asks the user works this way:
  Claude Code shows its questions as a form. Agents of older versions cannot be
  asked through the hub. Their way, a request from the server to the agent,
  needs a session, which the hub does not keep. So the server hears that the
  agent cannot be asked, and does without.
- **Cache hints.** To 2026-07-28 agents, the tool list and the instructions say
  they hold for 5 minutes (`ttlMs`, 0 while servers are still starting), and
  only for that agent (`cacheScope: "private"`): what an agent gets depends on
  its headers.
- **Results** lose the server's name and version that a 2026-07-28 server puts
  in each one (`_meta`, `io.modelcontextprotocol/serverInfo`): the agent knows
  which tool it called.
- **Tasks** (the extension for long calls the agent checks on later) are not
  passed on: none of the servers this was built against offers them.

### Skills

A server of MCP 2026-07-28 may also serve skills (the Skills extension). A skill
is a folder of instructions with a name and a description, which an agent loads
when a task calls for it. The hub serves the skills of all its servers as its
own, and one of its own.

- **How agents get them.** The hub lists the skills (`skills/list`, and each
  `SKILL.md` in `resources/list`, as the spec asks). It reads their files
  (`resources/read` of `skill://` URIs) from the server that listed them. It
  serves no other resources. Agents tell skills apart by name, so of two with
  the same name only the first is passed on (the hub's own, then in config
  order). `mcp-hub status` shows each server's skills and says when one is
  left out that way, or when there are more than the 100 Claude Code shows of
  one server, which the hub is to it.
- **What they cost.** An agent lists every skill's name and description up
  front, in every session, and reads a skill's files only when it uses it. The
  30 skills of the servers this was built against take about 6,900 characters
  (about 1,700 tokens):
  - Cloudflare: 24 skills, about 5,800 characters
  - another server: 5 skills
  - the hub's own skill

  Claude Code's `/skills` puts each at 30 to 160 tokens. In a test of these 30
  (as local skills, since `claude -p` does not load MCP skills), they added
  about 2,700 tokens to each session, which the prompt cache absorbs after the
  first. Unrelated tasks loaded none of them. Asked how to add a server, the
  agent loaded `mcp-hub` every time, and needed 3 turns instead of 7–10 and
  58k tokens instead of 135k. An interactive session loaded `hub:mcp-hub`
  through the hub the same way. `mcp-hub stats` shows which skills agents load.
  To keep a server's skills from agents, give it `"skills": false`.
- **When the hub knows of them.** The hub learns that a server serves skills
  once it has connected to it, and remembers this across restarts. Until then
  it does not offer them. A `perAgent` server's skills are not passed on.
- **The hub's own skill, `mcp-hub`.** It covers adding a server, connecting an
  agent, and finding out why a server or its tools are missing. It comes with
  this README as a file to read for the details. It is built into the binary
  (`skills/mcp-hub/SKILL.md`), so it always matches the version that serves it.
  `"skills": false` at the top level of the config turns it off, along with
  every server's skills unless a server says `true`.
- **Agents.** Claude Code (2.1.331 on) loads MCP skills in interactive sessions,
  on Pro, Max and Ultra plans (a Team or Enterprise organization turns them
  on). It shows them as `hub:<skill>` in `/skills`. Not in `claude -p`, the
  Agent SDK or cloud sessions, where it only lists three more tools for
  resources, by name. Codex does not ask for skills yet.

### Long descriptions

An agent that loads a tool takes in its whole description and those of its
parameters, each time. Most are a few hundred characters; some servers put a
manual in one (a single tool of 40,000 characters costs about 10,000 tokens per
load). The hub cuts any description longer than `maxDescription` characters
where a paragraph or line ends, and appends a note saying how much is missing
and how to get it:

    [mcp-hub cut the rest, 37512 more characters. To read all of it, call
    hub__describe with {"tool": "posthog__exec"}.]

`hub__describe` is a tool of the hub's own, listed whenever something was cut.
It returns the cut descriptions of that tool in full, so nothing is lost: an
agent that needs the detail asks for it once, and the others never carry it.
Every tool stays listed under its name, and what a tool does comes first in its
description, so finding the right tool works as before. `mcp-hub stats` says how
many tools were cut and what that saves; set `"maxDescription": 0` on a server
whose tools work worse for it.

### Large results

A tool result goes into the agent's context whole. The hub can trim that:

- **`maxResult`** (default 40000 characters, about 10,000 tokens): a larger
  result is written to a file, and the agent gets, instead of it, the file's
  path, the result's size and its first 2000 characters. It reads what it needs
  from the file (JSON is written indented, so `jq`, `grep` or a range of lines
  work). The files are in `~/.local/state/mcp-hub/results/`, readable by you
  alone, and deleted after an hour. Agents have such limits of their own, but
  higher ones: Claude Code does the same past about 25,000 tokens. A tool with
  an output schema must answer with structured content, and clients turn down a
  success without it ("has an output schema but did not return structured
  content"). So its kept result goes to the agent as an error, with a line saying
  why. The same goes for any result of such a tool that comes without structured
  content: one a hub further up kept in a file, or one its server left out.
- **`compactResults`** (off by default): drops fields that say nothing (`null`,
  `""`, `[]`, `{}`) from JSON results. Some servers return every field of every
  record, set or not; for those it saves up to a third. A server whose agents
  need to tell "empty" from "missing" should leave it off.

Both apply to the text of a result and to its structured copy
(`structuredContent`), which some servers send as well: agents differ in which
of the two they show their model (Claude Code the structured one, Codex both).
`mcp-hub stats` counts the results kept in files and what compacting saved.

### Local (stdio) servers

A server with a `command` instead of a `url` is a program the hub starts itself
and talks to over stdin/stdout, as an agent would. The same entry you would give
an agent works, with a `description` added:

    "profilery": {
      "command": "/Users/me/.vite-plus/js_runtime/node/24.14.0/bin/node",
      "args": ["--import", "file:///Users/me/Code/profilery/node_modules/tsx/dist/loader.mjs", "src/mcp/main.ts"],
      "cwd": "/Users/me/Code/profilery",
      "env": { "LOG_LEVEL": "warn" },
      "description": "My profile: projects, skills, certifications, trainings, languages"
    }

- `command`: an absolute path, or a program name looked up in `PATH`.
  (`"type": "stdio"`, as agents' configs often have, is accepted and ignored.)
- `args`, `env`, `cwd` (absolute): optional. `env` is added to the hub's own
  environment; a value may take variables of the hub's own, `${VAR}` or
  `${VAR:-fallback}`, filled in each time the server starts
  (`"PATH": "/opt/homebrew/bin:${PATH}"`). A `$` without `{` is just a `$`,
  and `$${` is a literal `${`.
- `secretEnv`: optional list of environment variables whose values are kept in
  the keyring instead of the config, e.g. `"secretEnv": ["GITHUB_TOKEN"]`.
  Store each with `mcp-hub set-token <name> <VAR>` (input hidden).
- `envFiles`: optional, environment variables whose values are read from files
  of their own each time the server starts, never copied, e.g.
  `"envFiles": {"GITHUB_PERSONAL_ACCESS_TOKEN": "/etc/github/token"}`. The
  same checks as `bearerFile` apply.
- `idleTimeout`: optional, in seconds; how long the server may go without a tool
  call before the hub stops it. 600 (10 minutes) by default, `0` to never stop it.
- `maxMemoryMb`: optional; stop the server when it uses more memory than this,
  e.g. `"maxMemoryMb": 1024`. No limit by default.
- `perAgent`: optional, `true` to give every agent session a copy of its own,
  for a server that keeps state between calls (a browser's open pages, a
  debugger's session) that two agents must not share. `maxCopies` (4 by
  default) is how many may run at once. See "One copy per agent" below.

**`PATH` is minimal.** The service does not load your shell profile, so it
typically sees only system directories such as `/usr/bin` and `/bin`: Homebrew,
nvm, `npx`, `uvx` and the like are not found. Give `command` as an absolute path
and, for launchers that start other programs (`npx` needs `node`), set
`"env": { "PATH": "/opt/homebrew/bin:/usr/bin:/bin" }`, which is used for the
lookup too.

How it runs:

- Started on first use, shared by every agent, and restarted on the next request
  if it exits. It runs in its own process group, so stopping it also stops
  anything it started.
- Stopped when no agent has called one of its tools for `idleTimeout`, and
  started again by the next call, which then also waits for the server to start.
  Agents still see its tools meanwhile, from the hub's copy of the list, and
  listing them does not start it. Only the first list after the hub itself
  started does, to learn the tools.
- A tool call may take 5 minutes. When one runs out of time the hub pings the
  server, and if it does not answer within 5 seconds stops it, so that the next
  call gets a new process instead of one that is stuck.
- On Linux the systemd unit caps the memory of the hub and all its local
  servers together (`MemoryHigh=2G`, `MemoryMax=3G`): past the first they are
  slowed down, at the second the kernel kills the largest process, normally the
  server that leaks, and the hub starts it again on its next call. To change the
  numbers: `systemctl --user edit mcp-hub`, then for example
  `[Service]` / `MemoryMax=6G`.
- With `maxMemoryMb`, on Linux and macOS, the hub measures every 15 seconds the
  memory of the server and of everything it started (resident memory, as `ps`
  reports it) and stops it when that is above the limit twice in a row. A call
  in progress then fails; the next one starts the server again. This is for a
  server that grows slowly: one that takes gigabytes within seconds is only
  stopped in time by the unit's cap.
- It runs in `cwd` (else the hub's directory), not in the agent's project, and
  agents' MCP roots are not forwarded. Servers meant to work on "the current
  repo" (filesystem, git) are better configured in each agent directly, unless
  they take the folder as a tool parameter: see `folderArgument`.
- The hub's log says when it starts (with its pid) and when and why it stops.
  Its stderr goes there too, one line per message prefixed with the
  server name. If it fails to start, `mcp-hub status` shows the error line it
  printed last.
- `oauth` and `bearer` do not apply; servers that need a login of their own
  usually keep it in their own files.

#### One copy per agent

Normally one process serves every agent. With `"perAgent": true` each agent
session gets its own:

    "chrome-devtools": {
      "command": "/usr/bin/node",
      "args": ["/opt/chrome-devtools-mcp/out/Default/gen/src/bin/chrome-devtools-mcp.js", "--isolated=true", "--headless=true"],
      "perAgent": true,
      "maxCopies": 4,
      "maxMemoryMb": 1500,
      "description": "Chrome DevTools for agents: open pages, inspect, debug, measure"
    }

- A session's copy starts on its first tool call, never for listing tools: the
  list comes from the hub's copy of it, which a short-lived process fetches
  once (then whenever a copy starts, the list is fetched again).
- A copy stops when its session ends (`mcp-hub connect` tells the hub as the
  agent closes it), when the `mcp-hub connect` process is gone (checked every
  15 seconds, for an agent that was killed), and after `idleTimeout` without a
  tool call. The next call of the same session then starts a new copy, which
  begins anew (no open pages).
- With `maxCopies` copies running, a call from another session is refused with
  an error saying so; copies that stopped do not count.
- `idleTimeout`, `maxMemoryMb` and the unit's memory cap apply to each copy,
  or to all together for the cap: keep `maxCopies` × what a copy may use under
  `MemoryMax`.
- It needs agents set up with `mcp-hub connect`, which names the session. A
  session that has no name (an agent set up with `headers`) gets the tools
  listed, and an error saying why on calling one.
- Subagents of one agent share its MCP connection, hence its copy.

## Day to day

    mcp-hub status             # can every upstream be reached? (asks the running hub)
    mcp-hub status --json      # the same as JSON, for scripts (with each server's unlisted and missing tools, and "auth")
    mcp-hub stats              # what the hub did lately (see "Measurements")
    mcp-hub login <server>     # OAuth login in the browser (also to re-login)
    mcp-hub login <server> --paste  # the same from a browser on another device
    mcp-hub import [--write]   # the servers in your agents' own configs, for the hub's
    mcp-hub logout <server>    # delete stored credentials for a server
    mcp-hub set-token <server> # static token for a "bearer" server
    mcp-hub set-token <server> <VAR>  # a "secretEnv" value for a local server
    mcp-hub token [--rotate]   # print (or replace) the hub token
    mcp-hub check [--wait N]   # does the hub answer? (exit status 0 if so)
    mcp-hub connect            # what agents run: MCP on stdin/stdout, forwarded to the hub
    mcp-hub headers            # what agents run: the HTTP headers for the hub, as JSON
    mcp-hub update [--check]   # update to the latest release (one-line installs)
    mcp-hub update <version>   # install a specific version, e.g. to go back
    mcp-hub help               # all commands

On a terminal the output has colors and symbols; piped or redirected it is plain
text (`status` then prints `ok`/`FAIL` per server, for scripts). `NO_COLOR=1`
turns colors off everywhere, `CLICOLOR_FORCE=1` on.

Restart after editing the config:

    systemctl --user restart mcp-hub                     # Linux
    launchctl kickstart -k gui/$(id -u)/dev.mcp-hub      # macOS

Stopping takes a few seconds at most: calls still running get 3 seconds to
finish, and local servers that do not exit within 2 more are killed. After a
restart the hub lists every server's tools at once, from the lists it saved
before (`~/.local/state/mcp-hub/tools/`), and fetches them again as each server
starts.

Update: `mcp-hub update` for one-line installs (it runs that release's
`install.sh`: checksum check, binary swap, service restart; config, logins and
token stay). For a clone: `git pull && bin/install-service.sh`. On macOS the
Keychain asks once more after each update, during the install: click *Always
Allow* (see [Signing on macOS](#signing-on-macos)).

`mcp-hub status` asks the running hub, which has the servers' logins at hand
and checks them all at once; only when no hub runs does it connect to each
server itself.

Logs (`RUST_LOG=debug` in the service environment for more detail; local
servers' stderr is logged at `info` under the target `mcp_hub::stderr`, so
`RUST_LOG=info,mcp_hub::stderr=warn` silences it):

    journalctl --user -u mcp-hub -f                     # Linux
    tail -f ~/Library/Logs/mcp-hub.log                   # macOS

Upstream logins (`login`, `set-token`) and `token --rotate` are picked up
without a restart (a local server that is already running keeps its environment
until it restarts). Config changes need one.

### Signing in

When a server turns the hub's credentials down, the agent is not left with an
error code: the call ends with a note naming the server and the command that
fixes it, which the agent can pass on to you, as

    mcp-hub: sentry wants the hub to sign in again: the owner can run "mcp-hub login sentry"

(`set-token` for a `bearer` server, the file for `bearerFile`). `mcp-hub status
--json` gives each server that takes credentials an `"auth"` of `"signedIn"` or
`"signedOut"`; `mcp-hub stats` counts the calls that waited on a sign-in
(`signed_out`) and those the hub refused.

OAuth logins are kept alive by the hub:

- An access token that expires is refreshed in the background ahead of time
  (5 minutes before, or half-way for a short-lived one), not on the call that
  finds it expired.
- A server that turns an access token down gets one refresh and the call is
  tried again, before the agent hears of it.
- A refresh token the server rejects is kept, not deleted, and the server shows
  as signed out until `mcp-hub login`: a passing fault on its side does not cost
  the login.
- When the keyring cannot store a refreshed token (locked, or its service
  restarting), the hub keeps it in memory, uses it, and stores it at the next
  chance, instead of losing the login; a newer one stored by `mcp-hub login`
  meanwhile wins.

### Tool search

An agent can take the hub's tools in two of the hub's own instead of all of
them: `hub__tool_search` finds tools by what they do (words of their name and
description, or an exact name) and returns their full definitions, at most
about 8,000 characters at a time; `hub__tool_call` calls one by name. The tools
of `alwaysLoad` are still listed. That suits agents with no tool search of their
own (Codex, Cursor, Claude Desktop) and many servers' tools: each turn then
carries two definitions instead of hundreds. Claude Code searches tools by
itself and does not need it.

It is up to each agent: set `MCP_HUB_TOOL_SEARCH=1` in the environment of its
`mcp-hub connect` (Codex: `env = { MCP_HUB_TOOL_SEARCH = "1" }` under
`[mcp_servers.hub]`; JSON configs: `"env": {"MCP_HUB_TOOL_SEARCH": "1"}`), or send
the header `x-mcp-hub-tool-search: 1`. Calls through `hub__tool_call` are
recorded under the tool they call; `mcp-hub stats` says how many came that way.

To do this for some servers only, for every agent, give those servers
`"searchOnly": true`: the other servers' tools are listed as before.

### When a call goes wrong

- A server that turns a call down for its arguments (a JSON-RPC
  "invalid params" error, or a result that reads like a validation error) gets
  the agent a line more, listing the arguments the tool takes, which are
  required, their types and choices, so that the next try is right:

      mcp-hub: fake__lookup takes these arguments, and no others: q (string, required); limit (integer); sort (one of "new", "old").

- A call that runs out of time (`callTimeout`, `toolTimeouts`) ends with a note
  saying after how long.
- A call the config does not allow (`tools`, `readOnly`, a server left out in
  this folder or by `skipWhenEnv`) is refused with a note saying why, and never
  reaches the server.

### Measurements

The hub keeps a record of what it does, to see which tools are used, what
fails and what costs agents context:

    mcp-hub stats              # the last 7 days
    mcp-hub stats --days 30    # another period
    mcp-hub stats --all        # also name the tools nobody called
    mcp-hub stats --json       # the same numbers, for a script or an agent

It shows, per tool, the calls, failures, durations and result sizes; how many
agent sessions there were and what share called each server (for agents set up
with `mcp-hub connect`, which names the session); how many skills agents get
up front, and which they loaded; the same per agent (an agent that was not given a server shows as "without <server>");
how often each server connected, stopped and why, and failed; and, asked of the
running hub as an agent behind `mcp-hub connect` in the current folder gets
them, what the tools cost an agent's context and which were never called:

- **Up front:** the hub's instructions and the tools' names. Claude Code, Codex
  and Cursor load MCP tools through a tool search of their own by default: a
  session starts with only these, whatever the number of tools.
- **Loaded:** what a model reads of a tool once its agent loads it (its name,
  description and input schema, as compact JSON; agents leave the output
  schema and annotations out), per server and for the largest tools. The total
  is what an agent without tool search carries on every turn.

The record is a file on this machine,
`~/.local/state/mcp-hub/events.jsonl` (`$XDG_STATE_HOME` is honoured), readable
by you alone: one line of JSON per tool call, tool list, server start, stop and
failure. It holds names, sizes, durations and outcomes, and the hub's own error
messages; never the arguments of a call or what it returned. Nothing is sent
anywhere. It is kept to about 8 MB (some 50,000 events), the oldest half
dropped when full; delete the directory to start over.

### Activity record

The hub can also say what it is doing right now, for a dashboard or a status
page to read, in the activity record's format: two files in a folder you name
in the config:

```json
"activity": {"dir": "/var/lib/activity/mcp-hub"}
```

It is off without that key. The folder must exist and be writable by the
hub: the hub never creates it (whoever reads it sets it up, with the
permissions that decide who may read it).

- `now.json`, rewritten (to a temporary file, then renamed) on every change and
  at most every 2 seconds: the calls in flight (server, tool, the agent's name,
  when they started), "N servers, M tools", one problem per server that failed
  or disconnected (`server:<name>`, with its error), the last call, and in
  `extra` the hub's version and pid, each server's state, the agent sessions
  active in the last 30 minutes, the calls in flight and in the last hour, the
  hub's memory (RSS) and its cgroup's against its limit.
- `history.jsonl`: one line per call (`kind` "call": when, how long, ok, error
  or cancelled, the agent's name, the server, tool and result sizes) and per
  server connect, stop and failure (`kind` "server"). The file is opened,
  appended to and closed for each line.

Like the record above, they hold names, sizes, durations, outcomes and the
hub's error messages; never a call's arguments or result, and never a session's
id. Both files are readable by everyone (0644, whatever the hub's umask): the
folder's permissions decide who reads them. When the hub stops it writes
state "off".

### Troubleshooting

- **Agent shows no hub tools**: `mcp-hub check`. No answer means the service is
  not running: check the logs. `401` from the agent means its token is stale: if
  the agent's config holds the token itself, copy the current one from
  `mcp-hub token`, or better, set it up with `connect` or `headers`.
- **Some servers' tools missing right after a restart**: agents set up with
  `connect` are told when they arrive. Claude Code set up with `headers` keeps
  the list it got when its session started: `/mcp` → hub → reconnect.
- **`mcp-hub update` or `install-service.sh` says the hub is not running**: the
  new binary is in place; run the command it prints, then `mcp-hub check`. On
  macOS, look first for a Keychain dialog: the hub waits for it.
- **One server missing**: `mcp-hub status`. A failure saying to log in means its
  login is missing or expired: run `login` (or `set-token`) again; over SSH,
  `login <server> --paste`. "Nothing
  listens on" means the program that serves it is not running, such as a desktop
  app that is closed.
- **Local server fails with "cannot start"**: the `command` path is wrong, or a bare
  name is not in the service's `PATH` (see [Local (stdio) servers](#local-stdio-servers)).
  "connection closed: initialize response" means it started but exited: the
  `stderr:` part of the message usually says why.
- **Local server works in a terminal but not in the hub (Linux)**: the systemd
  unit restricts sockets to IPv4, IPv6 and Unix ones (`RestrictAddressFamilies`),
  and the server inherits that.
- **Error ends with "next attempt in 40s"**: that server failed (unreachable,
  rate limited, did not start) and the hub leaves it alone for a while instead
  of trying on every request: 5 seconds after the first failure, doubling with
  each further one up to 5 minutes. Restart the hub to try at once. A missing or
  expired login is never delayed this way.
- **Log says it is waiting for the keyring**: unlock the keyring (log in to the
  desktop session); the hub retries every 10 seconds.
- **Port in use**: change `port` (and the URL in every agent) or `loginPort` in
  the config.

## Files

- Config: `~/.config/mcp-hub/config.json` (example: `config.example.json`)
- Binary: `~/.local/bin/mcp-hub` (installer) or `~/.cargo/bin/mcp-hub` (from source)
- Record for `mcp-hub stats`: `~/.local/state/mcp-hub/events.jsonl`
- Activity record, when the config names a folder: `now.json`, `history.jsonl` there
- Results too large to pass on whole: `~/.local/state/mcp-hub/results/` (kept an hour)
- Each server's last tool list, for a restarted hub: `~/.local/state/mcp-hub/tools/`
- Secrets, only with `MCP_HUB_SECRETS_DIR` set: one file per key in that folder
  (see [Secrets in files](#secrets-in-files))
- Service, Linux: `~/.config/systemd/user/mcp-hub.service`, generated from `systemd/`
- Service, macOS: `~/Library/LaunchAgents/dev.mcp-hub.plist`, generated from `launchd/`
- The hub's own skill: `skills/mcp-hub/SKILL.md`, built into the binary with this README
- Code: `src/http.rs` (inbound checks), `src/hub.rs` (tool merging and routing),
  `src/connect.rs` (what agents run to reach the hub),
  `src/upstream.rs` (HTTP and stdio upstreams), `src/oauth.rs`, `src/login.rs`,
  `src/secrets.rs` (keyring), `src/stats.rs` (the record and `mcp-hub stats`),
  `src/activity.rs` (the activity record),
  `src/results.rs` (`maxResult`, `compactResults`), `src/skill.rs` (the hub's own skill)

### Secrets in files

Where there is no keyring, as for a hub run as a system service under a user
of its own, set `MCP_HUB_SECRETS_DIR` to an absolute path: the hub then keeps
its secrets there instead, one file per key, named after the key, and never
looks in the keyring. It is never chosen on its own, so a keyring that is
merely locked never sends tokens to disk. The keys:

- `hub:inbound-token`: the token agents use (`mcp-hub token`)
- `<server>:oauth`: a server's OAuth credentials, as JSON (`mcp-hub login`)
- `<server>:bearer`: a server's static token (`mcp-hub set-token <server>`)
- `<server>:env:<var>`: a `secretEnv` value, the variable's name in lower case
  (`mcp-hub set-token <server> <VAR>`)

Each file holds the secret, optionally followed by a newline. A missing or
empty file means no secret. The folder must exist and not be writable by
anyone; no file may be writable by others than its owner (0600 or 0640 are
right), and one anyone may read gets a warning in the log. `mcp-hub serve`
checks them all at startup and refuses to start over a bad one; every read
checks again. The hub writes a file (an OAuth refresh, `set-token`) by writing
a new one next to it and renaming it over the old, so a reader never sees half
a token; the file keeps its group and its mode, at most 0640, and a new one is
0600. The hub's user therefore needs write access to the folder for logins and
refreshes; files it only reads (a static token) may belong to another user, as
long as the hub's user may read them.

Permissions are the only protection: anyone who can read the files, root
included, has the tokens. Use `bearerFile` or `envFiles` to read a token
another program keeps in its own file, without a copy.

## Security model

- Listens on `127.0.0.1` only; the bind address is hardcoded.
- Every request must come from loopback, have the exact `Host`
  (`127.0.0.1:3050` or `localhost:3050`), no `Origin` header (so browser pages
  are refused), and the bearer token (compared in constant time).
- Besides `/mcp`, the hub answers two paths, with the token too, for `mcp-hub`
  itself: `/reload-token` (`token --rotate`) makes it read its token from the
  keyring again, `/status` (`status`) has it ask every server for its tools and
  answers with the count or the error per server. Nothing else.
- Upstream OAuth credentials, static tokens and the hub token live in the OS
  keyring: on Linux the Secret Service (schema `dev.mcp-hub.Secret`, attribute
  `key`), on macOS the login Keychain (one generic password, service `mcp-hub`,
  account `mcp-hub/vault`, holding them all as JSON).
  Unless `MCP_HUB_SECRETS_DIR` says otherwise (see
  [Secrets in files](#secrets-in-files)), nothing secret is written to disk by
  mcp-hub, and nothing is synced between machines.
- The record for `mcp-hub stats` says which tools were called, when and by which
  agent, not with what or what came back; it stays on this machine, in a
  directory only you can read.
- The activity record, when it is on, says the same without the session ids,
  in files anyone may read: put its folder where only those who should see it
  can reach it.
- A result larger than `maxResult` is written to a file in that same directory
  for the agent to read, and deleted after an hour.
- The hub token only grants access to this localhost endpoint. Agents set up
  with `mcp-hub connect` or `mcp-hub headers` get it from the keyring each time,
  so it is in none of their config files, where a search or a pasted config
  would show it.
- Local servers run as you, with the hub's environment plus their `env`: anyone
  who can edit the config can run commands as you (as with any agent's MCP
  config). Put tokens in `secretEnv` rather than `env`, which is plain text in
  the config file.
- The keyring is readable by any process running as you while you are logged in
  (on macOS, other apps get a prompt). It protects against disk theft and stray
  files, not against your own user.
- The key of the `mcp-hub release` signing certificate is only in this
  repository's GitHub Actions secrets, which sign the releases.

## Development

    cargo test                 # unit tests + end-to-end tests with fake HTTP and stdio upstreams
    cargo clippy --all-targets

To try a change to the service setup next to the hub you use, give the test
instance its own name, binary, config (with another `port`) and state:

    MCP_HUB_SERVICE=mcp-hub-test MCP_HUB_BIN=/tmp/hub-test/mcp-hub \
      MCP_HUB_CONFIG=/tmp/hub-test/config.json MCP_HUB_STATE=/tmp/hub-test/state \
      bin/install-service.sh

(on macOS name it `dev.mcp-hub-test`). It shares the keyring, so do not rotate
the token from it. Remove it afterwards: `systemctl --user disable --now
mcp-hub-test` and its unit file, or `launchctl bootout gui/$(id -u)/dev.mcp-hub-test`
and its plist.

### Releasing

1. Bump `version` in `Cargo.toml` (and run `cargo build` so `Cargo.lock` follows), commit, push.
2. GitHub → Actions → **Release** → *Run workflow* (or `gh workflow run release.yml -R narcisoaf/mcp-hub`).

The workflow (`.github/workflows/release.yml`) creates a draft release, then on
Linux and macOS in parallel runs the tests, builds the `linux-x86_64` and
`macos-universal` archives (with SHA-256 checksums) and uploads them, and
finally publishes `v<version>`. It refuses to overwrite a published release; a
draft left by a failed run is replaced on the next run.

The macOS binary is signed with the certificate in the repository secrets
`MACOS_SIGN_P12` (a PKCS#12 file, base64) and `MACOS_SIGN_PASSWORD`; the
workflow fails without them. They were made with:

    openssl req -x509 -newkey rsa:3072 -sha256 -days 7305 -nodes -keyout key.pem -out cert.pem \
      -subj "/CN=mcp-hub release" -addext "basicConstraints=critical,CA:false" \
      -addext "keyUsage=critical,digitalSignature" -addext "extendedKeyUsage=critical,codeSigning"
    openssl rand -base64 32 | tr -d '\n' > pass
    openssl pkcs12 -export -inkey key.pem -in cert.pem -name "mcp-hub release" \
      -certpbe PBE-SHA1-3DES -keypbe PBE-SHA1-3DES -macalg sha1 -passout file:pass -out sign.p12
    base64 -w0 sign.p12 | gh secret set MACOS_SIGN_P12 && gh secret set MACOS_SIGN_PASSWORD < pass
    rm key.pem cert.pem pass sign.p12

(The old PKCS#12 algorithms because macOS cannot read OpenSSL 3's default.) A
new certificate works the same, and so would an Apple Developer ID one (change
the name in the workflow's `awk`; add notarization). That one has a Team ID, so
the Keychain would stop asking after updates.
