# mini-md-mcp

An MCP server, in Rust, exposing a git repository of markdown notes to all of the
user's agents. See `README.md` for what it does and how to run it.

## Commands

```bash
cargo test
```

```bash
cargo clippy --all-targets
```

```bash
cargo fmt
```

## Code map

- `src/main.rs`: command line, polling and shutdown.
- `src/server.rs`: MCP tools, server instructions and the HTTP router.
- `src/store.rs`: reads and writes, including the sync protocol.
- `src/git.rs`: wrapper around the `git` binary.
- `src/notes.rs`: path validation, hashes and descriptions.
- `src/auth.rs`: bearer tokens.
- `tests/server.rs`: end-to-end tests, using a real MCP client and git remote.

## Design

### Goals

- One shared memory for every agent (Claude Code, Codex, Pi, Hermes) in every
  environment (TUI, Claude Code on the web).
- The notes hold preferences, investigations and lessons learnt. It's a small
  directory, which the user reviews by hand.
- Agents routinely change notes as they work, and the user tells them to remember
  things. Writing must be as easy as reading.
- Do very little: read and write markdown files in a git repository.

### Everyone uses the same API

Periodic "dreaming" sessions, which tidy and improve the notes, use the same MCP
tools as everyone else. That's why `delete`, `move` and `history` exist. There
are no modes, roles or read-only paths, and preferences are writable like
anything else.

A dreaming session should have its own token, so its commits can be reviewed with
`git log -p --author=dream`. Its prompt can be a note too.

Changes go live immediately. Review happens afterwards in git, not through pull
requests. Using git directly also works, because the server picks up anything
pushed to the remote.

### Git sync

A private GitHub repository is the source of truth, and the server's clone is a
disposable cache. For each write, with one writer at a time:

1. Fetch, and reset the clone to the remote.
2. Apply the change to the working tree and commit it.
3. Push. If that fails because someone else pushed first, start again.

Changes are described as operations ("replace this text"), not as file contents,
so they can be applied again to a newer version. This means there are never
merges or conflicts. A change that no longer applies is an error, and the agent
reads the note again.

A successful write is always on GitHub. The cost is that writes take a second or
two, and fail while GitHub is unreachable. Reads come from the clone, which is
also refreshed by polling, so they're fast and work offline.

`write` (when replacing) and `delete` take the hash that `read` returned, so
agents can't discard changes they haven't seen. `edit` doesn't need it, because
the old text has to match exactly once.

New paths can't differ from existing ones only by case. A `preferences.md` beside
`PREFERENCES.md` would never be shown to agents, and the two can't be checked out
together on macOS.

There are no multi-note transactions. Merging notes takes several commits, and
saving the merged note before deleting the originals means that an interrupted
session leaves duplicates instead of losing content.

We run the `git` binary, not a library, because it handles SSH keys and
credentials for us.

### Getting agents to use it

Agents tend to ignore tools that nobody mentions, so:

- The server's MCP instructions say when to read and save notes, and include
  `PREFERENCES.md`. Claude Code cuts instructions at 4,096 characters. The tools
  refuse to make preferences too long to fit. If a direct push does, they're cut
  with a request to `read` the file.
- `list` shows the `description` from each note's frontmatter, or its first line.
  It's generated on demand, so there's no index file to maintain or conflict.
- `search` ranks notes that contain any of the words, because agents often
  include a word that the right note doesn't. Rare words count for more, as do
  words in paths and headings.
- Tool errors say what to do next.

Clients also limit the size of results (about 25,000 tokens in Claude Code), so
output is capped, and `read` names any notes that it left out.

### Authentication

Static bearer tokens, one per client, with only their hashes on disk. The client's
name becomes the commit author. All the agents above support a static header, so
there's no need for OAuth. HTTPS is the job of a reverse proxy.

HTTP requests are stateless, so restarting the server doesn't break sessions.

### Out of scope

- Semantic search: word search is enough for a small directory.
- Files other than markdown, and multiple repositories or users.
- Rewriting links when a note moves: agents can find them with `search`.
