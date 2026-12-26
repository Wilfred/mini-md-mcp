//! Bearer tokens, one per client. Only SHA-256 hashes are stored on disk.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::Write,
    path::Path,
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::Response,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The name of the authenticated client, which becomes the commit author.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Client(pub String);

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenFile {
    /// Client name to hex-encoded token hash.
    #[serde(default)]
    tokens: BTreeMap<String, String>,
}

impl TokenFile {
    fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("could not parse {}", path.display()))
    }
}

/// Maps token hashes to client names.
#[derive(Debug)]
pub struct Tokens(HashMap<String, Client>);

impl Tokens {
    pub fn load(path: &Path) -> Result<Self> {
        let file = TokenFile::load(path)?;
        ensure!(
            !file.tokens.is_empty(),
            "{} contains no tokens",
            path.display()
        );

        let mut clients = HashMap::new();
        for (name, hash) in file.tokens {
            check_name(&name)?;
            clients.insert(hash, Client(name));
        }
        Ok(Self(clients))
    }

    fn client(&self, token: &str) -> Option<&Client> {
        self.0.get(&hash(token))
    }
}

/// Generate a token for `name`, add its hash to the file at `path`, and return
/// the token.
pub fn add_token(path: &Path, name: &str) -> Result<String> {
    check_name(name)?;

    let mut file = if path.exists() {
        TokenFile::load(path)?
    } else {
        TokenFile::default()
    };
    if file.tokens.contains_key(name) {
        bail!(
            "{} already has a token for {name:?}: remove that line first to replace it",
            path.display()
        );
    }

    let token = hex::encode(rand::random::<[u8; 32]>());
    file.tokens.insert(name.to_owned(), hash(&token));

    let text = toml::to_string(&file)?;
    // Write in place, so the file keeps its owner and permissions.
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o640);
    options
        .open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .with_context(|| format!("could not write {}", path.display()))?;

    Ok(token)
}

fn hash(token: &str) -> String {
    hex::encode(Sha256::digest(token))
}

/// Names are used in git author fields, so keep them simple.
fn check_name(name: &str) -> Result<()> {
    let valid = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    ensure!(
        !name.is_empty() && name.chars().all(valid),
        "invalid client name {name:?}: use letters, digits, - and _"
    );
    Ok(())
}

/// Reject requests without a known bearer token, and record the client on the
/// others.
pub async fn require_token(
    State(tokens): State<Arc<Tokens>>,
    mut request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let client = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .and_then(|(_, token)| tokens.client(token.trim()))
        .cloned()
        .ok_or(StatusCode::UNAUTHORIZED)?;

    request.extensions_mut().insert(client);
    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn added_tokens_identify_their_client() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tokens.toml");

        let codex = add_token(&path, "codex").unwrap();
        let claude = add_token(&path, "claude").unwrap();

        let tokens = Tokens::load(&path).unwrap();
        assert_eq!(tokens.client(&codex), Some(&Client("codex".into())));
        assert_eq!(tokens.client(&claude), Some(&Client("claude".into())));
        assert_eq!(tokens.client("nope"), None);
        assert!(!fs::read_to_string(&path).unwrap().contains(&codex));
    }

    #[test]
    fn duplicate_and_invalid_names_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tokens.toml");

        add_token(&path, "codex").unwrap();
        assert!(add_token(&path, "codex").is_err());
        assert!(add_token(&path, "a <b>").is_err());
        assert!(add_token(&path, "").is_err());
    }
}
