//! Reading and writing notes in a clone of the remote repository.
//!
//! The remote is the source of truth and the clone is a cache. A write only
//! succeeds once it has been pushed. If someone else pushed first, we discard
//! our commit and apply the change again on top of theirs, so there's never
//! anything to merge.

use std::{
    path::Path,
    sync::{Arc, PoisonError},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use cap_std::{ambient_authority, fs::Dir};
use ignore::WalkBuilder;
use tokio::sync::{Mutex, RwLock};

use crate::{
    git::Repo,
    notes::{NotePath, content_hash, relative_path},
    server::MAX_PREFERENCES_CHARS,
};

/// Sent to clients when they connect, so agents see it without calling a tool.
pub const PREFERENCES: &str = "PREFERENCES.md";

/// How often to retry a write when others keep pushing before us.
const MAX_ATTEMPTS: usize = 5;

#[derive(Clone, Debug)]
pub struct Note {
    pub path: NotePath,
    pub content: String,
}

#[derive(Clone, Debug)]
pub enum Change {
    Write {
        path: NotePath,
        content: String,
        expected_hash: Option<String>,
    },
    Edit {
        path: NotePath,
        old: String,
        new: String,
    },
    Delete {
        path: NotePath,
        expected_hash: String,
    },
    Move {
        from: NotePath,
        to: NotePath,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Saved {
    /// The new commit, or `None` if the change had no effect.
    pub commit: Option<String>,
    /// The hash of the note's new content, unless it was deleted.
    pub hash: Option<String>,
}

#[derive(Clone)]
pub struct Store(Arc<Inner>);

struct Inner {
    repo: Repo,
    /// The working tree. Paths can't escape it, even through symlinks.
    root: Dir,
    max_note_bytes: Option<usize>,
    /// Held while talking to the remote, so there's one writer at a time.
    sync: Mutex<()>,
    /// Held while using the working tree, but not during network requests, so
    /// reads stay fast.
    tree: RwLock<()>,
    /// The saved content of [`PREFERENCES`], which is needed in contexts that
    /// can't wait for `tree`.
    preferences: std::sync::RwLock<Arc<str>>,
}

impl Store {
    pub async fn open(
        remote: &str,
        branch: &str,
        dir: &Path,
        max_note_bytes: Option<usize>,
    ) -> Result<Self> {
        let repo = Repo::open(remote, branch, dir).await?;
        if let Err(e) = repo.fetch().await {
            tracing::warn!("starting with the notes from the last run: {e:#}");
        }
        repo.reset_to_remote().await?;

        let root = Dir::open_ambient_dir(dir, ambient_authority())?;
        let inner = Inner {
            repo,
            root,
            max_note_bytes,
            sync: Mutex::new(()),
            tree: RwLock::new(()),
            preferences: std::sync::RwLock::new("".into()),
        };
        inner.update_preferences();
        Ok(Self(Arc::new(inner)))
    }

    /// Update our copy from the remote.
    pub async fn pull(&self) -> Result<()> {
        let _sync = self.0.sync.lock().await;
        self.0.pull().await
    }

    pub fn preferences(&self) -> Arc<str> {
        let preferences = self.0.preferences.read();
        Arc::clone(&preferences.unwrap_or_else(PoisonError::into_inner))
    }

    /// All the notes in a file or directory, sorted by path.
    pub async fn notes(&self, path: &str) -> Result<Vec<Note>> {
        let path = relative_path(path)?;
        let _tree = self.0.tree.read().await;
        self.0.notes(&path)
    }

    /// Save a change to the remote. This continues if the caller goes away, so
    /// that a disconnecting client can't interrupt git.
    pub async fn apply(
        &self,
        author: &str,
        message: Option<String>,
        change: Change,
    ) -> Result<Saved> {
        let inner = Arc::clone(&self.0);
        let author = author.to_owned();
        let message = message
            .filter(|message| !message.trim().is_empty())
            .unwrap_or_else(|| change.default_message());

        tokio::spawn(async move {
            let _sync = inner.sync.lock().await;
            inner.apply(&author, &message, &change).await
        })
        .await?
    }

    pub async fn history(
        &self,
        since: Option<&str>,
        path: Option<&str>,
        limit: usize,
    ) -> Result<String> {
        let path = path
            .map(relative_path)
            .transpose()?
            .filter(|path| !path.is_empty());
        self.0.repo.log(since, path.as_deref(), limit).await
    }
}

impl Inner {
    async fn pull(&self) -> Result<()> {
        self.repo.fetch().await?;
        let _tree = self.tree.write().await;
        self.repo.reset_to_remote().await?;
        self.update_preferences();
        Ok(())
    }

    fn update_preferences(&self) {
        let content = self.root.read_to_string(PREFERENCES).unwrap_or_default();
        *self
            .preferences
            .write()
            .unwrap_or_else(PoisonError::into_inner) = content.into();
    }

    async fn apply(&self, author: &str, message: &str, change: &Change) -> Result<Saved> {
        for _ in 0..MAX_ATTEMPTS {
            self.pull().await?;
            let base = self.repo.remote_head().await?;

            let saved = {
                let _tree = self.tree.write().await;
                match self.commit(author, message, change).await {
                    Ok(saved) => saved,
                    Err(e) => {
                        self.repo.reset_to_remote().await?;
                        return Err(e);
                    }
                }
            };
            if saved.commit.is_none() {
                return Ok(saved);
            }

            let Err(push_error) = self.repo.push().await else {
                self.update_preferences();
                return Ok(saved);
            };

            // Find out whether the push arrived despite the error, or lost a
            // race, or can't work.
            let fetched = self.repo.fetch().await;
            if self.repo.is_pushed().await {
                self.update_preferences();
                return Ok(saved);
            }
            {
                let _tree = self.tree.write().await;
                self.repo.reset_to_remote().await?;
            }
            if fetched.is_err() || self.repo.remote_head().await? == base {
                return Err(push_error.context("the change was not saved"));
            }
            tracing::info!("the remote changed during a write, trying again");
        }
        bail!("the change was not saved, because the remote kept changing: try again")
    }

    async fn commit(&self, author: &str, message: &str, change: &Change) -> Result<Saved> {
        let hash = self.edit_tree(change)?;
        let commit = self.repo.commit(author, message).await?;
        Ok(Saved { commit, hash })
    }

    /// Change the working tree, returning the hash of the resulting note.
    fn edit_tree(&self, change: &Change) -> Result<Option<String>> {
        match change {
            Change::Write {
                path,
                content,
                expected_hash,
            } => {
                let current = self.read(path)?;
                match (&current, expected_hash) {
                    (None, None) => {
                        if let Some(existing) = self.case_variant(path)? {
                            bail!("{path} differs only by case from {existing}: use that instead");
                        }
                    }
                    (None, Some(_)) => bail!(
                        "{path} no longer exists: omit expected_hash if you want to create it"
                    ),
                    (Some(_), None) => bail!(
                        "{path} already exists: use edit, or read it and pass its hash as \
                         expected_hash to replace it"
                    ),
                    (Some(current), Some(expected)) => check_hash(path, current, expected)?,
                }
                self.check_size(path, current.as_deref(), content)?;
                self.write(path, content)?;
                Ok(Some(content_hash(content)))
            }
            Change::Edit { path, old, new } => {
                let current = self.read_existing(path)?;
                ensure!(!old.is_empty(), "the text to replace can't be empty");
                match current.matches(old.as_str()).count() {
                    1 => {}
                    0 => bail!("the text to replace isn't in {path}: read it again"),
                    n => bail!(
                        "the text to replace occurs {n} times in {path}: include more of the \
                         surrounding text"
                    ),
                }
                let content = current.replacen(old.as_str(), new, 1);
                self.check_size(path, Some(&current), &content)?;
                self.write(path, &content)?;
                Ok(Some(content_hash(&content)))
            }
            Change::Delete {
                path,
                expected_hash,
            } => {
                check_hash(path, &self.read_existing(path)?, expected_hash)?;
                self.root.remove_file(path.as_str())?;
                Ok(None)
            }
            Change::Move { from, to } => {
                let content = self.read_existing(from)?;
                ensure!(
                    !self.root.try_exists(to.as_str())?,
                    "{to} already exists: choose another path, or delete it first"
                );
                // Changing the case of the note itself is fine.
                if let Some(existing) = self.case_variant(to)?
                    && existing != from.as_str()
                {
                    bail!("{to} differs only by case from {existing}: choose another path");
                }
                if to.as_str() == PREFERENCES {
                    check_preferences_size(None, &content)?;
                }
                self.create_parent(to)?;
                self.root.rename(from.as_str(), &self.root, to.as_str())?;
                Ok(Some(content_hash(&content)))
            }
        }
    }

    fn read(&self, path: &NotePath) -> Result<Option<String>> {
        match self.root.read_to_string(path.as_str()) {
            Ok(content) => Ok(Some(content)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("could not read {path}")),
        }
    }

    fn read_existing(&self, path: &NotePath) -> Result<String> {
        self.read(path)?
            .ok_or_else(|| anyhow!("{path} doesn't exist"))
    }

    /// Refuse changes that take a note over a size limit. Notes that are already
    /// too long may stay that way or shrink, so they can be tidied in steps.
    fn check_size(&self, path: &NotePath, current: Option<&str>, new: &str) -> Result<()> {
        if let Some(max) = self.max_note_bytes
            && new.len() > max
            && current.is_none_or(|current| new.len() > current.len())
        {
            bail!(
                "{path} would be {} bytes, and the limit is {max}: remove what's no longer \
                 useful, or move a separate subject to its own note",
                new.len()
            );
        }
        if path.as_str() == PREFERENCES {
            check_preferences_size(current, new)?;
        }
        Ok(())
    }

    /// Find an existing file or directory that differs from `path`, or from one
    /// of its parents, only by case.
    fn case_variant(&self, path: &NotePath) -> Result<Option<String>> {
        let mut parent = String::new();
        for name in path.as_str().split('/') {
            let entries = match parent.as_str() {
                "" => self.root.entries()?,
                parent => self.root.read_dir(parent)?,
            };
            let mut variant = None;
            let mut exists = false;
            for entry in entries {
                let entry = entry?.file_name().to_string_lossy().into_owned();
                if entry == name {
                    exists = true;
                } else if entry.to_lowercase() == name.to_lowercase() {
                    variant = Some(entry);
                }
            }

            let prefix = match parent.as_str() {
                "" => String::new(),
                parent => format!("{parent}/"),
            };
            if !exists {
                return Ok(variant.map(|variant| prefix + &variant));
            }
            parent = prefix + name;
        }
        Ok(None)
    }

    fn write(&self, path: &NotePath, content: &str) -> Result<()> {
        self.create_parent(path)?;
        self.root
            .write(path.as_str(), content)
            .with_context(|| format!("could not write {path}"))
    }

    fn create_parent(&self, path: &NotePath) -> Result<()> {
        if let Some(parent) = path.parent() {
            self.root
                .create_dir_all(parent)
                .with_context(|| format!("could not create {parent}"))?;
        }
        Ok(())
    }

    fn notes(&self, path: &str) -> Result<Vec<Note>> {
        if path.ends_with(".md") {
            let path = NotePath::new(path)?;
            let content = self.read_existing(&path)?;
            return Ok(vec![Note { path, content }]);
        }
        ensure!(
            path.is_empty() || self.root.is_dir(path),
            "{path} doesn't exist"
        );

        let root = self.repo.dir();
        let mut notes = vec![];
        for entry in WalkBuilder::new(root.join(path))
            .standard_filters(false)
            .hidden(true)
            .build()
        {
            let entry = entry?;
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let Some(relative) = entry.path().strip_prefix(root)?.to_str() else {
                continue;
            };
            // Skips other kinds of file.
            let Ok(path) = NotePath::new(relative) else {
                continue;
            };
            match self.read_existing(&path) {
                Ok(content) => notes.push(Note { path, content }),
                Err(e) => tracing::warn!("skipping a note: {e:#}"),
            }
        }
        notes.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(notes)
    }
}

impl Change {
    fn default_message(&self) -> String {
        match self {
            Self::Write {
                path,
                expected_hash: None,
                ..
            } => format!("Create {path}"),
            Self::Write { path, .. } => format!("Rewrite {path}"),
            Self::Edit { path, .. } => format!("Edit {path}"),
            Self::Delete { path, .. } => format!("Delete {path}"),
            Self::Move { from, to } => format!("Move {from} to {to}"),
        }
    }
}

/// Preferences that are too long would be cut in the server's instructions.
fn check_preferences_size(current: Option<&str>, new: &str) -> Result<()> {
    let size = |content: &str| content.trim().chars().count();
    let new = size(new);
    ensure!(
        new <= MAX_PREFERENCES_CHARS || current.is_some_and(|current| new <= size(current)),
        "{PREFERENCES} would be {new} characters, and only {MAX_PREFERENCES_CHARS} can be shown to \
         every agent: shorten it, or put details in other notes"
    );
    Ok(())
}

fn check_hash(path: &NotePath, current: &str, expected: &str) -> Result<()> {
    ensure!(
        content_hash(current) == expected,
        "{path} has changed since you read it: read it again"
    );
    Ok(())
}
