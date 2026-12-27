//! Paths, hashes and descriptions of individual notes.

use std::{
    fmt,
    path::{Component, Path},
};

use anyhow::{Result, bail, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// A normalized relative path to a markdown file, using `/` separators.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NotePath(String);

impl NotePath {
    pub fn new(path: &str) -> Result<Self> {
        let path = relative_path(path)?;
        ensure!(
            path.ends_with(".md"),
            "invalid path {path:?}: note paths must end in .md"
        );
        Ok(Self(path))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn parent(&self) -> Option<&str> {
        self.0.rsplit_once('/').map(|(parent, _)| parent)
    }
}

impl fmt::Display for NotePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Normalize a path to a file or directory. The root directory is "".
pub fn relative_path(path: &str) -> Result<String> {
    if path.contains(|c: char| c == '\\' || c.is_control()) {
        bail!("invalid path {path:?}: backslashes and control characters aren't allowed");
    }

    let mut parts = vec![];
    for component in Path::new(path).components() {
        match component {
            Component::CurDir => {}
            // Links between notes use these.
            Component::ParentDir if parts.pop().is_some() => {}
            Component::Normal(part) => {
                let part = part.to_string_lossy();
                ensure!(
                    !part.starts_with('.'),
                    "invalid path {path:?}: hidden files aren't allowed"
                );
                parts.push(part.into_owned());
            }
            _ => bail!("invalid path {path:?}: paths are relative to the notes directory"),
        }
    }
    Ok(parts.join("/"))
}

/// Identifies a version of a note, so writers can't overwrite changes they
/// haven't seen.
pub fn content_hash(content: &str) -> String {
    hex::encode(&Sha256::digest(content)[..6])
}

/// A one-line summary: `description` in the frontmatter, or else the first line
/// of text.
pub fn describe(content: &str) -> String {
    #[derive(Deserialize)]
    struct Frontmatter {
        description: Option<String>,
    }

    let (frontmatter, body) = split_frontmatter(content);
    let description = frontmatter
        .and_then(|yaml| yaml_serde::from_str::<Frontmatter>(yaml).ok())
        .and_then(|frontmatter| frontmatter.description)
        .filter(|description| !description.trim().is_empty());

    match description {
        Some(description) => description.split_whitespace().collect::<Vec<_>>().join(" "),
        None => body
            .lines()
            .map(|line| line.trim_start_matches('#').trim())
            .find(|line| !line.is_empty())
            .map(|line| truncate(line, 120).to_owned())
            .unwrap_or_default(),
    }
}

fn split_frontmatter(content: &str) -> (Option<&str>, &str) {
    let Some(rest) = content
        .strip_prefix("---\n")
        .or_else(|| content.strip_prefix("---\r\n"))
    else {
        return (None, content);
    };

    let mut end = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return (Some(&rest[..end]), &rest[end + line.len()..]);
        }
        end += line.len();
    }
    (None, content)
}

/// The longest prefix of `text` that fits in `max` bytes.
pub fn truncate(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_normalized() {
        assert_eq!(NotePath::new("./a//b.md").unwrap().as_str(), "a/b.md");
        assert_eq!(relative_path("a/").unwrap(), "a");
        assert_eq!(relative_path(".").unwrap(), "");
        assert_eq!(relative_path("a/../b/c.md").unwrap(), "b/c.md");
    }

    #[test]
    fn unsafe_paths_are_rejected() {
        for path in [
            "",
            "a",
            "a.txt",
            "/etc/a.md",
            "../a.md",
            "a/../../b.md",
            ".git/a.md",
            "a/.b.md",
            "a\\b.md",
            "a\nb.md",
        ] {
            assert!(NotePath::new(path).is_err(), "{path:?}");
        }
    }

    #[test]
    fn descriptions() {
        assert_eq!(describe("---\ndescription: Foo\n---\n# Bar"), "Foo");
        assert_eq!(describe("---\ntags: [x]\n---\n\n# Bar\n"), "Bar");
        assert_eq!(describe("---\n: [\n---\nBar"), "Bar");
        assert_eq!(describe("---\n\nno closing marker"), "---");
        assert_eq!(describe(""), "");
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        assert_eq!(truncate("aéb", 2), "a");
        assert_eq!(truncate("abc", 10), "abc");
    }
}
