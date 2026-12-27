# mini-md-mcp

A small MCP server that gives all your AI agents a shared memory: a git
repository of markdown files.

Run it on a server, and every agent (Claude Code, Codex, Pi, Hermes) can read
and write the same notes from any machine: your preferences, findings from past
investigations, and lessons learnt.

- **Just markdown in git.** A private GitHub repository is the source of truth.
  Every write is a commit, pushed before the agent is told it succeeded.
- **Safe with many agents.** Writes are applied on top of the latest version, and
  agents can't overwrite changes they haven't seen.
- **Preferences up front.** `PREFERENCES.md` is sent to agents when they connect.
- **Traceable.** Each client has its own token, and is the author of its commits.

## Tools

| Tool | Purpose |
|---|---|
| `list` | List notes with a one-line description of each |
| `read` | Read notes, or whole directories |
| `search` | Find the notes that best match some words |
| `write` | Create or replace a note |
| `edit` | Replace some text in a note |
| `delete` | Delete a note |
| `move` | Move or rename a note |
| `history` | Show recent changes, with diffs for a given path |

## Running it

You need `git`, and a repository with at least one commit on `main`. Create a
token for each client, then start the server:

```bash
mini-md-mcp add-token codex --tokens tokens.toml
```

```bash
mini-md-mcp serve --remote git@github.com:YOU/notes.git --clone ./notes --tokens tokens.toml
```

This serves MCP at `http://127.0.0.1:8080/mcp`. The clone is only a cache, and
local changes in it are discarded.

To keep notes short, add `--max-note-bytes 4096`. Changes that make a note longer
than that are refused.

### On a VPS

Use a [deploy key](https://docs.github.com/en/authentication/connecting-to-github-with-ssh/managing-deploy-keys)
with write access to the notes repository, and
[`deploy/mini-md-mcp.service`](deploy/mini-md-mcp.service) for systemd. The
service runs as a `mini-md-mcp` user, which must own `/etc/mini-md-mcp`,
containing `deploy_key` and `tokens.toml`.

Put a proxy in front for HTTPS, such as Caddy:

```
notes.example.com {
    reverse_proxy 127.0.0.1:8080
}
```

## Connecting agents

Clients need the URL `https://notes.example.com/mcp` and the header
`Authorization: Bearer TOKEN`.

- **Claude Code on the web:** add a
  [custom connector](https://claude.ai/customize/connectors) with that request
  header. It's also available in the TUI if you log in with a Claude
  subscription.
- **Claude Code TUI:** `claude mcp add --scope user --transport http notes URL --header "Authorization: Bearer TOKEN"`
- **Codex:** set `url` and `bearer_token_env_var` under `[mcp_servers.notes]` in
  `~/.codex/config.toml`.
- **Hermes:** set `url` and `headers` under `mcp_servers` in
  `~/.hermes/config.yaml`.
- **Pi:** use [pi-mcp-adapter](https://github.com/nicobailon/pi-mcp-adapter).

Agents use the notes more reliably if their global instructions mention them,
for example: "Check the notes MCP server for my preferences and relevant notes
before starting a task, and save lasting lessons there."
