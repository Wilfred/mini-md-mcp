//! The MCP tools and the HTTP service.

use std::{fmt::Write, sync::Arc};

use anyhow::Result;
use axum::{Router, http::request::Parts, middleware, routing::get};
use rmcp::{
    ServerHandler,
    handler::server::{tool::Extension, wrapper::Parameters},
    model::{Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
    },
};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::{
    auth::{Client, Tokens, require_token},
    notes::{NotePath, content_hash, describe, truncate},
    store::{Change, Note, PREFERENCES, Saved, Store},
};

/// Claude Code cuts off longer instructions.
const MAX_INSTRUCTIONS_CHARS: usize = 4096;

/// Clients limit the size of results: Claude Code allows about 25,000 tokens.
const MAX_OUTPUT_BYTES: usize = 48_000;

const MAX_SEARCH_RESULTS: usize = 10;
const MAX_MATCHES_PER_NOTE: usize = 5;
const MAX_LINE_BYTES: usize = 300;

const INSTRUCTIONS: &str = "\
The user's shared memory: markdown notes on their preferences, past investigations and lessons \
learnt, used by all their agents on all their machines.

- Before starting a task, `search` or `list` for relevant notes and `read` them.
- When the user asks you to remember something, or states a lasting preference, save it here.
- Save hard-won knowledge that would help in future sessions. Never save secrets.
- Prefer improving an existing note to creating a new one. Start new notes with frontmatter \
containing a one-line `description`, which `list` shows.
- PREFERENCES.md is shown to every agent, so keep it short. Put details in other notes.";

const PREFERENCES_HEADING: &str = "\n\n# PREFERENCES.md\n\n";

/// Longer preferences don't fit in the instructions. The other text is ASCII, so
/// its length in bytes is its length in characters.
pub(crate) const MAX_PREFERENCES_CHARS: usize =
    MAX_INSTRUCTIONS_CHARS - INSTRUCTIONS.len() - PREFERENCES_HEADING.len();
const _: () = assert!(INSTRUCTIONS.is_ascii() && PREFERENCES_HEADING.is_ascii());

#[derive(Deserialize, JsonSchema)]
struct ListArgs {
    /// Only list notes in this directory.
    directory: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ReadArgs {
    /// Notes, or directories to read every note inside. Use "." for everything.
    paths: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
struct SearchArgs {
    /// Words to look for, ignoring case. Notes needn't contain all of them, but
    /// those with more of them, or rarer ones, come first.
    query: String,
}

#[derive(Deserialize, JsonSchema)]
struct WriteArgs {
    /// For example "rust/error-handling.md".
    path: String,
    /// The complete content of the note.
    content: String,
    /// Required when replacing an existing note: its hash from `read`.
    expected_hash: Option<String>,
    /// A one-line commit message saying what changed.
    message: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct EditArgs {
    path: String,
    /// The exact text to replace. It must occur exactly once in the note.
    old: String,
    /// The text to put in its place.
    new: String,
    /// A one-line commit message saying what changed.
    message: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct DeleteArgs {
    path: String,
    /// The note's hash from `read`.
    expected_hash: String,
    /// A one-line commit message saying why.
    message: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct MoveArgs {
    from: String,
    /// The new path, which must not exist yet.
    to: String,
    /// A one-line commit message saying why.
    message: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct HistoryArgs {
    /// Only show commits after this time, for example "2026-01-31" or
    /// "2 weeks ago".
    since: Option<String>,
    /// Only show commits to this note or directory, with their diffs.
    path: Option<String>,
    /// The maximum number of commits. The default is 20.
    limit: Option<u16>,
}

#[derive(Clone)]
struct NotesServer {
    store: Store,
}

#[tool_router]
impl NotesServer {
    #[tool(
        description = "List the user's notes, with a one-line description of each.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list(
        &self,
        Parameters(ListArgs { directory }): Parameters<ListArgs>,
    ) -> Result<String, String> {
        let notes = self
            .store
            .notes(directory.as_deref().unwrap_or_default())
            .await
            .map_err(report)?;
        if notes.is_empty() {
            return Ok("There are no notes here yet.".to_owned());
        }

        let mut output = String::new();
        for Note { path, content } in notes {
            let _ = writeln!(output, "{path}: {}", describe(&content));
        }
        Ok(limit_output(output))
    }

    #[tool(
        description = "Read one or more of the user's notes. Each has a hash, which write and \
                       delete need.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn read(
        &self,
        Parameters(ReadArgs { paths }): Parameters<ReadArgs>,
    ) -> Result<String, String> {
        let mut notes: Vec<Note> = vec![];
        let mut errors = vec![];
        for path in &paths {
            match self.store.notes(path).await {
                Ok(found) => {
                    for note in found {
                        if !notes.iter().any(|n| n.path == note.path) {
                            notes.push(note);
                        }
                    }
                }
                Err(e) => errors.push(report(e)),
            }
        }
        if notes.is_empty() {
            return match errors.is_empty() {
                true => Ok("There are no notes here yet.".to_owned()),
                false => Err(errors.join("\n")),
            };
        }

        let mut output = String::new();
        let mut omitted = vec![];
        for Note { path, content } in notes {
            // Always include one note in full, or it could never be read.
            if !output.is_empty() && output.len() + content.len() > MAX_OUTPUT_BYTES {
                omitted.push(path.to_string());
                continue;
            }
            let hash = content_hash(&content);
            let _ = writeln!(output, "<note path=\"{path}\" hash=\"{hash}\">");
            output.push_str(&content);
            if !content.ends_with('\n') {
                output.push('\n');
            }
            output.push_str("</note>\n");
        }
        for error in errors {
            let _ = writeln!(output, "Error: {error}");
        }
        if !omitted.is_empty() {
            let _ = writeln!(
                output,
                "Left out to limit the size, read these separately: {}",
                omitted.join(", ")
            );
        }
        Ok(output)
    }

    #[tool(
        description = "Search the paths and content of the user's notes. Shows the matching \
                       lines, with the best matches first.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn search(
        &self,
        Parameters(SearchArgs { query }): Parameters<SearchArgs>,
    ) -> Result<String, String> {
        let query = query.to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        if words.is_empty() {
            return Err("the query is empty".to_owned());
        }

        let notes = self.store.notes("").await.map_err(report)?;
        let results = rank(&notes, &words);
        if results.is_empty() {
            return Ok("No notes contain any of those words.".to_owned());
        }

        let mut output = String::new();
        for Match { note, lines, .. } in results.iter().take(MAX_SEARCH_RESULTS) {
            let _ = writeln!(output, "{}: {}", note.path, describe(&note.content));
            for (number, line) in lines.iter().take(MAX_MATCHES_PER_NOTE) {
                let line = truncate(line.trim(), MAX_LINE_BYTES);
                let _ = writeln!(output, "  {number}: {line}");
            }
            if lines.len() > MAX_MATCHES_PER_NOTE {
                let _ = writeln!(output, "  ({} more)", lines.len() - MAX_MATCHES_PER_NOTE);
            }
        }
        if results.len() > MAX_SEARCH_RESULTS {
            let _ = writeln!(
                output,
                "({} weaker matches were left out)",
                results.len() - MAX_SEARCH_RESULTS
            );
        }
        Ok(limit_output(output))
    }

    #[tool(
        description = "Create a note in the user's shared memory, or replace one completely. To \
                       change part of a note, use edit.",
        annotations(destructive_hint = false, open_world_hint = false)
    )]
    async fn write(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<WriteArgs>,
    ) -> Result<String, String> {
        let change = Change::Write {
            path: note_path(&args.path)?,
            content: args.content,
            expected_hash: args.expected_hash,
        };
        self.apply(&parts, args.message, change).await
    }

    #[tool(
        description = "Replace some text in one of the user's notes. To add text, replace a \
                       nearby line with itself plus the addition.",
        annotations(destructive_hint = false, open_world_hint = false)
    )]
    async fn edit(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<EditArgs>,
    ) -> Result<String, String> {
        let change = Change::Edit {
            path: note_path(&args.path)?,
            old: args.old,
            new: args.new,
        };
        self.apply(&parts, args.message, change).await
    }

    #[tool(
        description = "Delete one of the user's notes. When merging notes, save the merged note \
                       before deleting the originals.",
        annotations(destructive_hint = true, open_world_hint = false)
    )]
    async fn delete(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<DeleteArgs>,
    ) -> Result<String, String> {
        let change = Change::Delete {
            path: note_path(&args.path)?,
            expected_hash: args.expected_hash,
        };
        self.apply(&parts, args.message, change).await
    }

    #[tool(
        name = "move",
        description = "Move or rename one of the user's notes. This doesn't update links to it: \
                       use search to find them.",
        annotations(destructive_hint = false, open_world_hint = false)
    )]
    async fn move_note(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(args): Parameters<MoveArgs>,
    ) -> Result<String, String> {
        let change = Change::Move {
            from: note_path(&args.from)?,
            to: note_path(&args.to)?,
        };
        self.apply(&parts, args.message, change).await
    }

    #[tool(
        description = "Show recent changes to the user's notes: when, by which agent, and which \
                       notes. Give a path to see diffs, including for deleted notes.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn history(
        &self,
        Parameters(HistoryArgs { since, path, limit }): Parameters<HistoryArgs>,
    ) -> Result<String, String> {
        let log = self
            .store
            .history(
                since.as_deref(),
                path.as_deref(),
                limit.unwrap_or(20).into(),
            )
            .await
            .map_err(report)?;
        if log.is_empty() {
            return Ok("There are no matching commits.".to_owned());
        }
        Ok(limit_output(log))
    }
}

impl NotesServer {
    async fn apply(
        &self,
        parts: &Parts,
        message: Option<String>,
        change: Change,
    ) -> Result<String, String> {
        let Some(Client(author)) = parts.extensions.get() else {
            return Err("the request has no authenticated client".to_owned());
        };
        let Saved { commit, hash } = self
            .store
            .apply(author, message, change)
            .await
            .map_err(report)?;

        let mut output = match commit {
            Some(commit) => format!("Saved in commit {commit}."),
            None => "Nothing to change.".to_owned(),
        };
        if let Some(hash) = hash {
            let _ = write!(output, " The note's hash is {hash}.");
        }
        Ok(output)
    }
}

#[tool_handler]
impl ServerHandler for NotesServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(instructions(&self.store.preferences()))
    }
}

/// Serve MCP at /mcp, for clients with one of `tokens`.
pub fn router(store: Store, tokens: Tokens, shutdown: CancellationToken) -> Router {
    let config = StreamableHttpServerConfig::default()
        // Without sessions, clients don't notice when the server restarts.
        .with_legacy_session_mode(false)
        .with_json_response(true)
        // This protects unauthenticated local servers against DNS rebinding. We
        // require a token instead, and proxies pass on the public host name.
        .disable_allowed_hosts()
        .with_cancellation_token(shutdown);
    let mcp = StreamableHttpService::new(
        move || {
            Ok(NotesServer {
                store: store.clone(),
            })
        },
        Arc::new(NeverSessionManager::default()),
        config,
    );

    Router::new()
        .route_service("/mcp", mcp)
        .layer(middleware::from_fn_with_state(
            Arc::new(tokens),
            require_token,
        ))
        .route("/health", get(|| async { "ok" }))
}

fn instructions(preferences: &str) -> String {
    let preferences = preferences.trim();
    if preferences.is_empty() {
        return INSTRUCTIONS.to_owned();
    }

    if preferences.chars().count() <= MAX_PREFERENCES_CHARS {
        return format!("{INSTRUCTIONS}{PREFERENCES_HEADING}{preferences}");
    }
    let start = format!(
        "{INSTRUCTIONS}\n\n# Start of {PREFERENCES}: it's too long to show here, so `read` it \
         before doing anything else\n\n{preferences}"
    );
    start.chars().take(MAX_INSTRUCTIONS_CHARS).collect()
}

struct Match<'a> {
    note: &'a Note,
    score: f64,
    /// Matching lines and their numbers, best first.
    lines: Vec<(usize, &'a str)>,
}

/// Find the notes containing any of `words`, which must be lowercase, with the
/// best matches first.
fn rank<'a>(notes: &'a [Note], words: &[&str]) -> Vec<Match<'a>> {
    let texts: Vec<(String, String)> = notes
        .iter()
        .map(|note| {
            let path = note.path.as_str().to_lowercase();
            (path, note.content.to_lowercase())
        })
        .collect();

    // Rare words say more about what a note is for than words like "the".
    let words: Vec<(&str, f64)> = words
        .iter()
        .map(|word| {
            let count = texts
                .iter()
                .filter(|(path, content)| path.contains(word) || content.contains(word))
                .count();
            (*word, (1.0 + notes.len() as f64 / count.max(1) as f64).ln())
        })
        .collect();
    let score = |text: &str| -> f64 {
        let found = words.iter().filter(|(word, _)| text.contains(word));
        found.map(|(_, weight)| weight).sum()
    };

    let mut matches = vec![];
    for (note, (path, content)) in notes.iter().zip(&texts) {
        let total = score(&format!("{path}\n{content}"));
        if total == 0.0 {
            continue;
        }
        let headings: Vec<&str> = content.lines().filter(|l| l.starts_with('#')).collect();

        let mut lines: Vec<(f64, usize, &str)> = note
            .content
            .lines()
            .enumerate()
            .map(|(i, line)| (score(&line.to_lowercase()), i + 1, line))
            .filter(|(score, ..)| *score > 0.0)
            .collect();
        lines.sort_by(|a, b| b.0.total_cmp(&a.0));

        matches.push(Match {
            note,
            score: total + score(path) + score(&headings.join("\n")),
            lines: lines.into_iter().map(|(_, i, line)| (i, line)).collect(),
        });
    }
    matches.sort_by(|a, b| {
        (b.score.total_cmp(&a.score)).then_with(|| b.lines.len().cmp(&a.lines.len()))
    });
    matches
}

fn note_path(path: &str) -> Result<NotePath, String> {
    NotePath::new(path).map_err(report)
}

fn report(error: anyhow::Error) -> String {
    tracing::info!("tool error: {error:#}");
    format!("{error:#}")
}

fn limit_output(mut output: String) -> String {
    if output.len() > MAX_OUTPUT_BYTES {
        output.truncate(output.floor_char_boundary(MAX_OUTPUT_BYTES));
        output.push_str("\n(The rest was left out to limit the size.)");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_include_preferences() {
        assert_eq!(instructions("\n"), INSTRUCTIONS);
        assert!(instructions("Use clap.\n").ends_with("\n\nUse clap."));
    }

    fn search(notes: &[(&str, &str)], words: &[&str]) -> Vec<String> {
        let notes: Vec<Note> = notes
            .iter()
            .map(|(path, content)| Note {
                path: NotePath::new(path).unwrap(),
                content: (*content).to_owned(),
            })
            .collect();
        let matches = rank(&notes, words);
        matches.iter().map(|m| m.note.path.to_string()).collect()
    }

    #[test]
    fn search_ranks_partial_matches() {
        let notes = [
            ("a.md", "the the the"),
            ("b.md", "the parser"),
            ("c.md", "the parser crashed"),
            ("d.md", "unrelated"),
        ];
        assert_eq!(
            search(&notes, &["the", "parser", "crashed", "again"]),
            ["c.md", "b.md", "a.md"]
        );
    }

    #[test]
    fn search_prefers_rare_words_paths_and_headings() {
        let notes = [
            ("a.md", "out of memory"),
            ("b.md", "out of date"),
            ("c.md", "out of tmpfs"),
            ("d.md", "# tmpfs"),
            ("tmpfs.md", "# tmpfs"),
        ];
        assert_eq!(search(&notes, &["tmpfs"]), ["tmpfs.md", "d.md", "c.md"]);
        assert_eq!(search(&notes, &["out", "of", "memory"])[0], "a.md");
    }

    #[test]
    fn preferences_at_the_limit_are_shown_whole() {
        let text = instructions(&"é".repeat(MAX_PREFERENCES_CHARS));
        assert_eq!(text.chars().count(), MAX_INSTRUCTIONS_CHARS);
        assert!(!text.contains("too long to show here"));
    }

    #[test]
    fn long_preferences_are_cut_with_a_warning() {
        let text = instructions(&"é".repeat(5000));
        assert_eq!(text.chars().count(), MAX_INSTRUCTIONS_CHARS);
        assert!(text.contains("too long to show here"));
    }
}
