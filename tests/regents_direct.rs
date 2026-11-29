//! Direct conversations (ticket #26): `regents agent open <name>` runs the
//! CLI of the agent, with its whole definition, in a visible pane of the
//! layout. The thread is in the "direct" group of the thread index, posts
//! nothing to a channel, and ends done with its session when its pane closes.
//! The fake `claude` records its arguments and its thread credential,
//! reports work, a block and an idle, then waits for a line and exits.

#![cfg(unix)]

mod regents_support;
pub mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use regents_support::{wait_until, Sandbox, SpawnedServer, REGENTS_BIN};
use serde_json::{json, Value};

const ROLE: &str = "Você é o Chief of Staff.";

struct Conversation {
    sandbox: Sandbox,
    folder: PathBuf,
    out: PathBuf,
    path: String,
    server: Option<SpawnedServer>,
}

impl Conversation {
    /// A workspace whose `chief` is a claude agent with a role, a model and
    /// `approval = auto`, and a server with the fake `claude` on its `PATH`.
    fn new() -> Self {
        let sandbox = Sandbox::new();
        let bin = sandbox.base.join("bin");
        let out = sandbox.base.join("fake");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&out).unwrap();
        let script = format!(
            r#"#!/bin/sh
out='{out}'
for arg in "$@"; do printf '%s\0' "$arg"; done > "$out/args.tmp"
mv "$out/args.tmp" "$out/args"
printf '%s %s' "$REGENTS_THREAD_ID" "$REGENTS_THREAD_TOKEN" > "$out/credential"
for state in working blocked working idle; do
  '{regents}' pane report-agent "$HERDR_PANE_ID" --source custom:fake-claude --agent claude --state $state > /dev/null
done
touch "$out/reported"
read line
"#,
            out = out.display(),
            regents = REGENTS_BIN,
        );
        let fake = bin.join("claude");
        fs::write(&fake, script).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let server = sandbox.start_server_with_env(&[("PATH", path.clone())]);
        let folder = sandbox.folder("projeto");
        let added = sandbox.cli(&["workspace", "add", folder.to_str().unwrap()]);
        assert_eq!(added["type"], "workspace_added", "{added}");
        fs::write(
            folder.join(".regents/agents/chief-of-staff.md"),
            format!(
                "+++\nname = \"chief\"\ncli = \"claude\"\nmodel = \"opus\"\napproval = \"auto\"\n+++\n{ROLE}\n"
            ),
        )
        .unwrap();
        Self {
            sandbox,
            folder,
            out,
            path,
            server: Some(server),
        }
    }

    /// Stops the server and starts a new one on the same session.
    fn restart(&mut self) {
        if let Some(server) = self.server.take() {
            self.sandbox.stop_server(server);
        }
        let path = ("PATH", self.path.clone());
        self.server = Some(self.sandbox.start_server_with_env(&[path]));
    }

    /// `regents agent open chief` from the workspace folder: the thread as
    /// `thread.get` shows it.
    fn open(&self) -> Value {
        let opened = self
            .sandbox
            .cli_in(&self.folder, &["agent", "open", "chief"]);
        assert_eq!(opened["type"], "thread_info", "{opened}");
        opened["thread"].clone()
    }

    /// The arguments of the last start of the fake, after it reported its
    /// states.
    fn take_args(&self) -> Vec<String> {
        let reported = self.out.join("reported");
        assert!(
            wait_until(Duration::from_secs(10), || reported.is_file()),
            "the fake claude did not start"
        );
        fs::remove_file(reported).unwrap();
        String::from_utf8(fs::read(self.out.join("args")).unwrap())
            .unwrap()
            .split_terminator('\0')
            .map(str::to_owned)
            .collect()
    }

    fn thread(&self, id: &str) -> Value {
        self.sandbox.cli_in(&self.folder, &["thread", "get", id])["thread"].clone()
    }

    fn wait_for_state(&self, id: &str, state: &str) -> Value {
        let mut thread = Value::Null;
        let reached = wait_until(Duration::from_secs(10), || {
            thread = self.thread(id);
            thread["state"] == state
        });
        assert!(reached, "thread {id} is not {state}: {thread}");
        thread
    }

    fn layout_pane(&self, pane_id: &str) -> Option<Value> {
        self.sandbox.api("pane.list", json!({}))["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pane| pane["pane_id"] == pane_id)
            .cloned()
    }
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> &'a str {
    let index = args
        .iter()
        .position(|arg| arg == flag)
        .unwrap_or_else(|| panic!("no {flag} in {args:?}"));
    &args[index + 1]
}

// critério 26.1
#[test]
fn agent_open_runs_the_cli_with_the_agent_definition_in_a_visible_focused_pane() {
    let conversation = Conversation::new();

    let thread = conversation.open();

    let pane_id = thread["pane_id"].as_str().expect("the thread has a pane");
    let pane = conversation
        .layout_pane(pane_id)
        .unwrap_or_else(|| panic!("pane {pane_id} is not in the layout"));
    assert!(
        pane["tab_id"].as_str().is_some_and(|tab| !tab.is_empty()),
        "{pane}"
    );
    assert_eq!(pane["focused"], true, "{pane}");
    let args = conversation.take_args();
    assert_eq!(flag_value(&args, "--append-system-prompt"), ROLE);
    assert_eq!(flag_value(&args, "--model"), "opus");
    assert!(
        args.contains(&"--dangerously-skip-permissions".to_owned()),
        "{args:?}"
    );
    assert_eq!(
        flag_value(&args, "--session-id"),
        thread["session_id"].as_str().unwrap()
    );
    // You talk to the CLI: it starts without a prompt.
    assert_eq!(args.last().map(String::as_str), Some("opus"), "{args:?}");
}

// critério 26.2: the client shell draws a thread without a channel in the
// "direct" group (`src/client/shell/tests/regents_threads.rs`).
#[test]
fn a_direct_conversation_is_a_thread_of_no_channel_in_the_index() {
    let conversation = Conversation::new();

    let thread = conversation.open();

    let listed = conversation
        .sandbox
        .cli_in(&conversation.folder, &["thread", "list"]);
    let threads = listed["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1, "{listed}");
    assert_eq!(threads[0]["id"], thread["id"]);
    assert_eq!(threads[0]["origin"], "direct", "{listed}");
    assert_eq!(threads[0]["channel"], Value::Null, "{listed}");
    assert_eq!(threads[0]["state"], "active", "{listed}");
    let snapshot = conversation.sandbox.client_shell_snapshot();
    assert!(
        regents_support::contains(&snapshot, b"direct"),
        "the client snapshot has no direct thread"
    );
}

// critério 26.3
#[test]
fn a_direct_conversation_posts_nothing_to_a_channel() {
    let conversation = Conversation::new();
    let channels = conversation.folder.join(".regents/channels");
    let before = regents_support::tree(&channels);

    let thread = conversation.open();
    // Work, a block and an idle.
    conversation.take_args();
    let pane_id = thread["pane_id"].as_str().unwrap();
    conversation
        .sandbox
        .api("pane.close", json!({"pane_id": pane_id}));
    conversation.wait_for_state(thread["id"].as_str().unwrap(), "done");

    // Every file of every channel is unchanged.
    assert_eq!(regents_support::tree(&channels), before);
}

// critério 26.4
#[test]
fn closing_the_pane_ends_the_thread_done_and_keeps_its_session() {
    let conversation = Conversation::new();
    let thread = conversation.open();
    let id = thread["id"].as_str().unwrap();
    conversation.take_args();
    // An idle does not end a direct conversation: you go on talking.
    assert_eq!(conversation.thread(id)["state"], "active");

    let pane_id = thread["pane_id"].as_str().unwrap();
    conversation
        .sandbox
        .api("pane.close", json!({"pane_id": pane_id}));

    let ended = conversation.wait_for_state(id, "done");
    assert_eq!(ended["session_id"], thread["session_id"], "{ended}");
    assert_eq!(ended["end_reason"], Value::Null, "{ended}");
    assert!(conversation.layout_pane(pane_id).is_none());

    // When the CLI exits, the thread also ends done.
    let second = conversation.open();
    let second_id = second["id"].as_str().unwrap();
    conversation.take_args();
    conversation.sandbox.api(
        "pane.send_text",
        json!({"pane_id": second["pane_id"], "text": "tchau\r"}),
    );
    let exited = conversation.wait_for_state(second_id, "done");
    assert_eq!(exited["session_id"], second["session_id"], "{exited}");
}

// review 26-r1 (restart): a restart interrupts a direct conversation, and
// `thread resume` opens it again in a new focused pane of the layout, with the
// whole definition of the agent, its CLI session and the thread credential.
#[test]
fn thread_resume_reopens_an_interrupted_direct_conversation_in_a_layout_pane() {
    let mut conversation = Conversation::new();
    let thread = conversation.open();
    let id = thread["id"].as_str().unwrap();
    let session = thread["session_id"].as_str().unwrap();
    conversation.take_args();
    conversation.restart();
    conversation.wait_for_state(id, "interrupted");
    // A claude transcript of the session, so the CLI can resume it.
    let project = conversation
        .sandbox
        .base
        .join("home/.claude/projects/-projeto");
    fs::create_dir_all(&project).unwrap();
    fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/regents/claude-2.1.332/one-turn.jsonl"
        ),
        project.join(format!("{session}.jsonl")),
    )
    .unwrap();

    let resumed = conversation
        .sandbox
        .cli_in(&conversation.folder, &["thread", "resume", id]);

    assert_eq!(resumed["thread"]["state"], "active", "{resumed}");
    assert_eq!(resumed["thread"]["origin"], "direct", "{resumed}");
    let pane_id = resumed["thread"]["pane_id"].as_str().expect("a pane");
    let pane = conversation
        .layout_pane(pane_id)
        .unwrap_or_else(|| panic!("pane {pane_id} is not in the layout"));
    assert_eq!(pane["focused"], true, "{pane}");
    let args = conversation.take_args();
    assert_eq!(flag_value(&args, "--resume"), session);
    assert_eq!(flag_value(&args, "--append-system-prompt"), ROLE);
    assert_eq!(flag_value(&args, "--model"), "opus");
    assert!(
        args.contains(&"--dangerously-skip-permissions".to_owned()),
        "{args:?}"
    );
    assert_eq!(args.last().map(String::as_str), Some("opus"), "no prompt");
    let credential = fs::read_to_string(conversation.out.join("credential")).unwrap();
    let (thread_id, token) = credential.split_once(' ').unwrap();
    assert_eq!(thread_id, id);
    assert!(!token.is_empty(), "the CLI has no thread token");
}
