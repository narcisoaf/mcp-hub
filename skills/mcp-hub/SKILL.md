---
name: mcp-hub
description: Set up and look after mcp-hub, the proxy the hub's MCP tools come through. Add, change or remove an MCP server (URL or local command, OAuth login, tokens), connect an agent to the hub, or find out why a server or its tools are missing or failing.
---

# mcp-hub

mcp-hub is one MCP server for every agent on this machine (Claude Code, Codex,
Cursor, Claude Desktop), standing in front of several upstream MCP servers. Their
tools reach the agent as `<server>__<tool>`, and the hub's instructions say what
each server is for. The full manual is `README.md`, a file of this skill
(`skill://mcp-hub/README.md`). It is long, so read only the section you need.

Everything is local to the machine: one config file, one service, and the
logins in the system keyring (GNOME keyring on Linux, Keychain on macOS).
`mcp-hub help` lists the commands, and its last line gives the config's path,
usually `~/.config/mcp-hub/config.json`.

## Look first

    mcp-hub --version
    mcp-hub status      # each server: tool count and MCP version, or what is wrong
    mcp-hub stats       # last 7 days: calls, failures, what the tools cost agents

## Add a server

0. If an agent on this machine already has the server in its own config,
   `mcp-hub import` shows it as an entry for the hub (nothing changes until
   `mcp-hub import --write <name>`, which also stores its secrets in the
   keyring). Then go on from step 3.
1. Find out how the server is reached and how it authenticates: a `url`
   (remote, over HTTP) or a `command` (a local program the hub starts). The
   server's docs usually show an entry for Claude Code or Cursor. The same entry
   works under the hub's `servers`, with a `description` added.
2. Copy the config first (`cp config.json config.json.before-<change>`). Then
   add an entry with a short name (`a-z`, `0-9`, `-`; not `hub`) and a
   `description`: one line saying what the server is for. Agents read it to
   decide when to look for its tools.

       "sentry": {"url": "https://mcp.sentry.dev/mcp", "description": "...", "oauth": {}}
       "github": {"url": "https://...", "description": "...", "bearer": true}
       "notes":  {"command": "/absolute/path/to/node", "args": ["server.js"],
                  "cwd": "/absolute/path", "description": "..."}

   - Remote servers use `"oauth": {}` for OAuth, `"bearer": true` for a static
     token, or neither if there is no login.
   - Local servers: the service has a minimal `PATH`. Give `command` as an
     absolute path, and for launchers such as `npx` or `uvx` set
     `"env": {"PATH": "..."}` (README: "Local (stdio) servers").
   - Secrets never go in the config. A local server's API key goes in
     `"secretEnv": ["API_KEY"]`, and its value in the keyring (step 4).
3. Restart the hub:
   - Linux: `systemctl --user restart mcp-hub`
   - macOS: `launchctl kickstart -k gui/$(id -u)/dev.mcp-hub`

   A restart interrupts every agent's calls in progress for a few seconds. If
   other agents may be busy, ask first.
4. Logins are for the user to do, in a terminal. Ask them to run the command,
   and never ask for a secret in the chat:
   - `mcp-hub login <server>` opens the browser for OAuth. Over SSH, or with
     no browser on the machine, `mcp-hub login <server> --paste`.
   - `mcp-hub set-token <server>` stores a bearer token, and
     `mcp-hub set-token <server> <VAR>` a `secretEnv` value. Both read the
     secret with hidden input.

   Neither needs a restart.
5. Run `mcp-hub status` until the server shows up with its tools. Agents
   connected through `mcp-hub connect` get the new tools at once. Others get
   them in their next session (Claude Code: `/mcp`, then reconnect).

More options for each server are in the README, under "Add upstream servers"
and "Local (stdio) servers":

- `idleTimeout`
- `maxDescription`, `maxResult` and `compactResults`, which keep large tools and
  results out of the agent's context
- `skipWhenEnv`
- `folderArgument`, where the hub fills in the agent's folder
- `tools`, the only tools of a server agents get, and `fixedArgs`, arguments
  the hub sets on every call and hides from agents
- `bearerFile` and `envFiles`, tokens read from files of their own
- `skills`
- `perAgent` and `maxCopies`, which give each agent its own copy of a stateful
  local server
- `maxMemoryMb`
- `callTimeout` and `toolTimeouts`, how long calls may take
- `headers`, extra HTTP headers, whose values may take `${VAR}` from the
  hub's environment (as `env` values may)
- `readOnly`, only the tools a server marks read-only
- `searchOnly`, a server's tools left out of agents' lists, found and called
  through `hub__tool_search` and `hub__tool_call`
- `onlyInFolders` and `skipInFolders`, servers only for agents working in
  some folders, or not in them
- `compactSchemas`, shorter tool definitions

## Connect an agent

    claude mcp add --scope user hub -- "$(command -v mcp-hub)" connect   # Claude Code
    codex mcp add hub -- "$(command -v mcp-hub)" connect                 # Codex

For Cursor, Claude Desktop and any other agent, see "Connect your agents" in
the README. Never write the hub's token into an agent's config: `mcp-hub connect`
and `mcp-hub headers` read it from the keyring.

## What the hub does to what agents get

- **Long tool descriptions** are cut, with a note at the end. Call
  `hub__describe` with `{"tool": "<server>__<tool>"}` to read them in full.
- **Large results** (over 40,000 characters by default) are written to a file.
  The agent gets the file's path and the result's beginning, and reads the rest
  from the file with `jq`, `grep` or a range of lines.
- **Skills** of the upstream servers are passed on, as this one is.
- **Arguments a server turns down** get the agent a line listing the arguments
  the tool takes.
- **Tool search**, for an agent whose `mcp-hub connect` has
  `MCP_HUB_TOOL_SEARCH=1`: it gets `hub__tool_search` and `hub__tool_call`
  instead of every tool (README: "Tool search").
- **Questions for the user** from a tool ("input required", in MCP 2026-07-28)
  are passed on when the agent speaks 2026-07-28 too.

## When something is missing or failing

- **No hub tools at all:** run `mcp-hub check`. No answer means the service is
  down. Read its log:
  - Linux: `journalctl --user -u mcp-hub -n 100`
  - macOS: `tail -n 100 ~/Library/Logs/mcp-hub.log`
- **One server missing:** run `mcp-hub status`.
  - "Log in" or "sign in again" means the login is missing or expired, so the
    user runs `mcp-hub login` or `mcp-hub set-token` again (the message names
    the command). `mcp-hub status --json` shows `"auth": "signedOut"` for it.
  - "Nothing listens on" means the program serving it is not running.
- **A local server "cannot start":** the path is wrong, or the name is not in
  the service's `PATH`. The `stderr:` part of the message says why it exited.
- **"next attempt in 40s":** the hub backs off from a failing server, for up to
  5 minutes. Fix the cause, then restart the hub to try at once.
- **Config changes do nothing:** they need a restart. Logins and tokens do not.

The README's "Troubleshooting" section has the rest.
