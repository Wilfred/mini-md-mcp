//! Runs the server over HTTP against a real git remote.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use mini_md_mcp::{
    auth::{Tokens, add_token},
    notes::NotePath,
    server::router,
    store::{Change, Store},
};
use rmcp::{
    RoleClient, ServiceExt,
    model::CallToolRequestParams,
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

/// A bare remote, and a clone of it standing in for the user's laptop.
struct Remote {
    temp: TempDir,
}

impl Remote {
    fn new(files: &[(&str, &str)]) -> Self {
        let remote = Self {
            temp: tempfile::tempdir().unwrap(),
        };
        let root = remote.temp.path();
        git(root, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        git(root, &["init", "-q", "-b", "main", "laptop"]);
        let url = remote.url();
        git(&remote.laptop(), &["remote", "add", "origin", &url]);
        remote.commit(files);
        git(&remote.laptop(), &["push", "-q", "origin", "main"]);
        remote
    }

    fn url(&self) -> String {
        self.path("remote.git").to_str().unwrap().to_owned()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    fn laptop(&self) -> PathBuf {
        self.path("laptop")
    }

    fn commit(&self, files: &[(&str, &str)]) {
        for (path, content) in files {
            let path = self.laptop().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        git(&self.laptop(), &["add", "-A"]);
        git(&self.laptop(), &["commit", "-q", "-m", "From the laptop"]);
    }

    fn commit_and_push(&self, files: &[(&str, &str)]) {
        git(
            &self.laptop(),
            &["pull", "-q", "--rebase", "origin", "main"],
        );
        self.commit(files);
        git(&self.laptop(), &["push", "-q", "origin", "main"]);
    }

    /// Install a hook that runs before the remote accepts a push.
    fn pre_receive(&self, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let hook = self.path("remote.git/hooks/pre-receive");
        std::fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The content of a file on the remote.
    fn show(&self, path: &str) -> String {
        git(&self.path("remote.git"), &["show", &format!("main:{path}")])
    }

    fn log(&self, format: &str) -> String {
        let format = format!("--format={format}");
        git(&self.path("remote.git"), &["log", "-1", &format, "main"])
    }

    async fn store(&self) -> Store {
        self.store_in("server").await.unwrap()
    }

    async fn store_in(&self, name: &str) -> anyhow::Result<Store> {
        Store::open(&self.url(), "main", &self.path(name), Some(100)).await
    }

    async fn client(&self) -> Client {
        let (url, token) = self.serve(self.store().await).await;
        Client::connect(&url, &token).await
    }

    async fn serve(&self, store: Store) -> (String, String) {
        let path = self.path("tokens.toml");
        let token = add_token(&path, "codex").unwrap();
        let tokens = Tokens::load(&path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = router(store, tokens, CancellationToken::new());
        tokio::spawn(async move { axum::serve(listener, router).await });
        (format!("http://{address}"), token)
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=Laptop", "-c", "user.email=l@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

struct Client(RunningService<RoleClient, ()>);

impl Client {
    async fn connect(url: &str, token: &str) -> Self {
        let config =
            StreamableHttpClientTransportConfig::with_uri(format!("{url}/mcp")).auth_header(token);
        let transport = StreamableHttpClientTransport::from_config(config);
        Self(().serve(transport).await.unwrap())
    }

    /// Call a tool, returning its error message if it failed.
    async fn call(&self, tool: &'static str, args: Value) -> Result<String, String> {
        let params =
            CallToolRequestParams::new(tool).with_arguments(args.as_object().unwrap().clone());
        let result = self.0.call_tool(params).await.unwrap();
        let text = result.content[0].as_text().unwrap().text.clone();
        match result.is_error {
            Some(true) => Err(text),
            _ => Ok(text),
        }
    }

    async fn hash(&self, path: &str) -> String {
        let text = self.call("read", json!({"paths": [path]})).await.unwrap();
        let (_, rest) = text.split_once("hash=\"").unwrap();
        rest.split_once('"').unwrap().0.to_owned()
    }
}

fn write(path: &str, content: &str) -> Change {
    Change::Write {
        path: NotePath::new(path).unwrap(),
        content: content.to_owned(),
        expected_hash: None,
    }
}

fn edit(path: &str, old: &str, new: &str) -> Change {
    Change::Edit {
        path: NotePath::new(path).unwrap(),
        old: old.to_owned(),
        new: new.to_owned(),
    }
}

#[tokio::test]
async fn reading() {
    let remote = Remote::new(&[
        ("PREFERENCES.md", "Use clap.\n"),
        (
            "rust/cli.md",
            "---\ndescription: CLI tips\n---\nUse clap for args\n",
        ),
        ("rust/data.json", "{}"),
        ("notes.md", "# Misc\n"),
    ]);
    let client = remote.client().await;

    let info = client.0.peer_info().unwrap();
    assert!(info.instructions.as_ref().unwrap().contains("Use clap."));

    assert_eq!(
        client.call("list", json!({})).await.unwrap(),
        "PREFERENCES.md: Use clap.\nnotes.md: Misc\nrust/cli.md: CLI tips\n"
    );
    assert_eq!(
        client
            .call("list", json!({"directory": "rust"}))
            .await
            .unwrap(),
        "rust/cli.md: CLI tips\n"
    );

    let text = client
        .call("read", json!({"paths": ["rust", "notes.md", "nope.md"]}))
        .await
        .unwrap();
    assert!(text.contains("<note path=\"rust/cli.md\""));
    assert!(text.contains("# Misc"));
    assert!(text.contains("Error: nope.md doesn't exist"));

    let text = client
        .call("search", json!({"query": "ARGS clap"}))
        .await
        .unwrap();
    assert_eq!(
        text,
        "rust/cli.md: CLI tips\n  4: Use clap for args\n\
         PREFERENCES.md: Use clap.\n  1: Use clap.\n"
    );
}

#[tokio::test]
async fn writing() {
    let remote = Remote::new(&[("README.md", "Hi\n")]);
    let client = remote.client().await;

    client
        .call(
            "write",
            json!({"path": "a/b.md", "content": "one\n", "message": "Add b"}),
        )
        .await
        .unwrap();
    assert_eq!(remote.show("a/b.md"), "one\n");
    assert_eq!(remote.log("%an: %s"), "codex: Add b\n");

    // Replacing a note needs its hash.
    let mut replace = json!({"path": "a/b.md", "content": "two\n"});
    assert!(client.call("write", replace.clone()).await.is_err());
    replace["expected_hash"] = "bad".into();
    assert!(client.call("write", replace.clone()).await.is_err());
    replace["expected_hash"] = client.hash("a/b.md").await.into();
    client.call("write", replace).await.unwrap();
    assert_eq!(remote.show("a/b.md"), "two\n");

    client
        .call("edit", json!({"path": "a/b.md", "old": "two", "new": "2"}))
        .await
        .unwrap();
    assert_eq!(remote.show("a/b.md"), "2\n");
    assert_eq!(remote.log("%s"), "Edit a/b.md\n");
    assert!(
        client
            .call("edit", json!({"path": "a/b.md", "old": "two", "new": "2"}))
            .await
            .is_err()
    );

    client
        .call("move", json!({"from": "a/b.md", "to": "c.md"}))
        .await
        .unwrap();
    assert!(
        client
            .call("move", json!({"from": "c.md", "to": "README.md"}))
            .await
            .is_err()
    );
    let hash = client.hash("c.md").await;
    client
        .call("delete", json!({"path": "c.md", "expected_hash": hash}))
        .await
        .unwrap();
    assert_eq!(
        client.call("list", json!({})).await.unwrap(),
        "README.md: Hi\n"
    );

    let text = client.call("history", json!({})).await.unwrap();
    assert!(
        text.contains("codex\n    Delete c.md\n") && text.contains("\nD\tc.md"),
        "{text}"
    );
    let text = client
        .call("history", json!({"path": "c.md"}))
        .await
        .unwrap();
    assert!(text.contains("-2"), "{text}");
}

#[tokio::test]
async fn new_preferences_reach_new_sessions() {
    let remote = Remote::new(&[("README.md", "Hi\n")]);
    let (url, token) = remote.serve(remote.store().await).await;
    let client = Client::connect(&url, &token).await;
    client
        .call(
            "write",
            json!({"path": "PREFERENCES.md", "content": "Be terse."}),
        )
        .await
        .unwrap();

    let client = Client::connect(&url, &token).await;
    let info = client.0.peer_info().unwrap();
    assert!(info.instructions.as_ref().unwrap().ends_with("Be terse."));
}

#[tokio::test]
async fn notes_cant_grow_past_the_limit() {
    let long = "x".repeat(150);
    let remote = Remote::new(&[("long.md", &long), ("ok.md", "y\n")]);
    let client = remote.client().await;

    let args = json!({"path": "new.md", "content": "x".repeat(101)});
    let error = client.call("write", args).await.unwrap_err();
    assert!(error.contains("101 bytes, and the limit is 100"), "{error}");
    let args = json!({"path": "ok.md", "old": "y", "new": long});
    assert!(client.call("edit", args).await.is_err());
    assert_eq!(remote.show("ok.md"), "y\n");

    // A long note can be shortened, even if it's still too long.
    let hash = client.hash("long.md").await;
    let args = json!({"path": "long.md", "content": "x".repeat(120), "expected_hash": hash});
    client.call("write", args).await.unwrap();
}

#[tokio::test]
async fn preferences_cant_outgrow_the_instructions() {
    let long = "x".repeat(4000);
    let remote = Remote::new(&[("PREFERENCES.md", "Be terse.\n"), ("long.md", &long)]);
    let store = Store::open(&remote.url(), "main", &remote.path("server"), None)
        .await
        .unwrap();

    let error = store
        .apply("codex", None, edit("PREFERENCES.md", "terse", &long))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("shown to every agent"));

    remote.commit_and_push(&[("PREFERENCES.md", &long)]);
    store
        .apply("codex", None, edit("PREFERENCES.md", &long, &long[1..]))
        .await
        .unwrap();
}

#[tokio::test]
async fn paths_differing_only_by_case_are_rejected() {
    let remote = Remote::new(&[("PREFERENCES.md", "Hi\n"), ("rust/cli.md", "x\n")]);
    let client = remote.client().await;

    for (path, existing) in [
        ("preferences.md", "PREFERENCES.md"),
        ("rust/CLI.md", "rust/cli.md"),
        ("Rust/new.md", "rust"),
    ] {
        let args = json!({"path": path, "content": "x"});
        let error = client.call("write", args).await.unwrap_err();
        assert!(error.contains(&format!("from {existing}:")), "{error}");
    }
    let args = json!({"from": "rust/cli.md", "to": "Preferences.md"});
    assert!(client.call("move", args).await.is_err());

    let args = json!({"from": "rust/cli.md", "to": "rust/CLI.md"});
    client.call("move", args).await.unwrap();
    assert_eq!(remote.show("rust/CLI.md"), "x\n");
}

#[tokio::test]
async fn paths_outside_the_notes_are_rejected() {
    let remote = Remote::new(&[("README.md", "Hi\n")]);
    std::fs::write(remote.path("secret.md"), "secret").unwrap();
    std::os::unix::fs::symlink("../secret.md", remote.laptop().join("link.md")).unwrap();
    remote.commit_and_push(&[("other.md", "x")]);
    let client = remote.client().await;

    for path in ["../secret.md", "link.md", ".git/config"] {
        let result = client.call("read", json!({"paths": [path]})).await;
        assert!(result.is_err(), "{path}: {result:?}");
    }
    for path in ["../secret.md", ".git/x.md", "x.txt"] {
        let args = json!({"path": path, "content": "x"});
        assert!(client.call("write", args).await.is_err(), "{path}");
    }
}

#[tokio::test]
async fn requests_need_a_token() {
    let remote = Remote::new(&[("README.md", "Hi\n")]);
    let (url, _) = remote.serve(remote.store().await).await;
    let http = reqwest::Client::new();

    let post = || http.post(format!("{url}/mcp")).body("{}");
    assert_eq!(post().send().await.unwrap().status(), 401);
    let response = post().bearer_auth("wrong").send().await.unwrap();
    assert_eq!(response.status(), 401);
    let response = http.get(format!("{url}/health")).send().await.unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn writes_build_on_changes_from_elsewhere() {
    let remote = Remote::new(&[("a.md", "one\ntwo\n")]);
    let store = remote.store().await;

    remote.commit_and_push(&[("a.md", "one\ntwo\nthree\n")]);
    store
        .apply("codex", None, edit("a.md", "one", "1"))
        .await
        .unwrap();
    assert_eq!(remote.show("a.md"), "1\ntwo\nthree\n");
}

#[tokio::test]
async fn concurrent_writers_all_succeed() {
    let remote = Remote::new(&[("a.md", "0 1 2 3\n")]);
    // Separate clones, so they can only coordinate through the remote.
    let stores = [
        remote.store_in("server1").await.unwrap(),
        remote.store_in("server2").await.unwrap(),
    ];

    let writes: Vec<_> = (0..4)
        .map(|i| {
            let store = stores[i % 2].clone();
            let change = edit("a.md", &i.to_string(), &format!("n{i}"));
            tokio::spawn(async move { store.apply("codex", None, change).await })
        })
        .collect();
    for write in writes {
        write.await.unwrap().unwrap();
    }
    assert_eq!(remote.show("a.md"), "n0 n1 n2 n3\n");
}

#[tokio::test]
async fn losing_a_race_reapplies_the_change() {
    let remote = Remote::new(&[("a.md", "one\ntwo\n")]);
    let store = remote.store().await;

    // Another commit lands while the first push is in progress.
    remote.commit(&[("a.md", "one\n2\n")]);
    let laptop = remote.laptop();
    remote.pre_receive(&format!(
        "rm hooks/pre-receive\n\
         unset GIT_QUARANTINE_PATH GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_DIR\n\
         git -C '{}' push -q origin main",
        laptop.display()
    ));
    store
        .apply("codex", None, edit("a.md", "one", "1"))
        .await
        .unwrap();
    assert_eq!(remote.show("a.md"), "1\n2\n");
    assert!(!remote.path("remote.git/hooks/pre-receive").exists());
}

#[tokio::test]
async fn rejected_pushes_leave_no_trace() {
    let remote = Remote::new(&[("a.md", "one\n")]);
    let store = remote.store().await;
    remote.pre_receive("echo computer says no >&2; exit 1");

    let error = store
        .apply("codex", None, write("b.md", "new"))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("computer says no"));
    assert_eq!(store.notes("").await.unwrap().len(), 1);
}

#[tokio::test]
async fn restarting_without_the_remote_serves_the_last_copy() {
    let remote = Remote::new(&[("a.md", "one\n")]);
    drop(remote.store().await);
    std::fs::rename(remote.path("remote.git"), remote.path("offline")).unwrap();

    let store = remote.store().await;
    assert_eq!(store.notes("").await.unwrap().len(), 1);
    assert!(
        store
            .apply("codex", None, write("b.md", "new"))
            .await
            .is_err()
    );
    assert_eq!(store.notes("").await.unwrap().len(), 1);
}

#[tokio::test]
async fn other_directories_are_left_alone() {
    let remote = Remote::new(&[("a.md", "one\n")]);
    std::fs::write(remote.laptop().join("a.md"), "uncommitted").unwrap();

    assert!(remote.store_in("laptop").await.is_err());
    let content = std::fs::read_to_string(remote.laptop().join("a.md")).unwrap();
    assert_eq!(content, "uncommitted");
}
