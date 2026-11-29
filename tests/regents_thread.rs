//! Mentions open hidden threads (ticket #9): a `@agent` mention in a human
//! message launches the agent CLI outside every tab, the thread registry of
//! the workspace records it, and the CLI process ends when the thread is
//! done. The tests put a fake `claude` on the server `PATH`.

#![cfg(unix)]

mod regents_support;
pub mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use regents_support::{wait_until, Sandbox, REGENTS_BIN};
use serde_json::Value;

/// A fake `claude` CLI. It records its arguments (NUL separated) and its
/// PID, prints `saida da thread`, reports `working`, posts the contents of the file `post` to `#geral`
/// when that file exists (the file `post-<thread id>` first, for one thread), waits for the file `go`, reports `idle` and then
/// stays alive, as an interactive CLI does. Before that, the thread
/// `<id>` runs `channel create` with the contents of the file `create-<id>`
/// when that file exists, and writes the JSON output to `created`; it runs `wiki add` with the
/// contents of the file `wiki-<id>` the same way, into `wiki-added`. After that post it also posts with
/// an invalid credential, posts to the workspace named in the file `other`
/// when that file exists, and reads the channel.
struct FakeClaude {
    bin: PathBuf,
    out: PathBuf,
}

impl FakeClaude {
    fn install(sandbox: &Sandbox) -> Self {
        let bin = sandbox.base.join("bin");
        let out = sandbox.base.join("fake");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&out).unwrap();
        let script = format!(
            r#"#!/bin/sh
out='{out}'
for arg in "$@"; do printf '%s\0' "$arg"; done > "$out/args.tmp"
mv "$out/args.tmp" "$out/args"
printf '%s' "$$" > "$out/pid"
echo 'saida da thread'
'{regents}' pane report-agent "$HERDR_PANE_ID" --source custom:fake-claude --agent claude --state working > /dev/null
create="$out/create-$REGENTS_THREAD_ID"
if [ -f "$create" ]; then
  '{regents}' channel create "$(cat "$create")" > "$out/created.tmp" 2>&1
  mv "$out/created.tmp" "$out/created"
fi
wiki="$out/wiki-$REGENTS_THREAD_ID"
if [ -f "$wiki" ]; then
  '{regents}' wiki add "$(cat "$wiki")" > "$out/wiki-added.tmp" 2>&1
  mv "$out/wiki-added.tmp" "$out/wiki-added"
fi
post="$out/post-$REGENTS_THREAD_ID"
[ -f "$post" ] || post="$out/post"
if [ -f "$post" ]; then
  '{regents}' channel post geral "$(cat "$post")" > "$out/posted.tmp"
  mv "$out/posted.tmp" "$out/posted"
  REGENTS_THREAD_TOKEN=invalida '{regents}' channel post geral "falsa" 2> "$out/refused.tmp"
  mv "$out/refused.tmp" "$out/refused"
  if [ -f "$out/other" ]; then
    '{regents}' channel post --workspace "$(cat "$out/other")" geral "fora" 2> "$out/elsewhere.tmp"
    mv "$out/elsewhere.tmp" "$out/elsewhere"
  fi
  '{regents}' channel read geral > "$out/read.tmp"
  mv "$out/read.tmp" "$out/read"
fi
while [ ! -f "$out/go" ]; do sleep 0.05; done
'{regents}' pane report-agent "$HERDR_PANE_ID" --source custom:fake-claude --agent claude --state idle > /dev/null
exec sleep 600
"#,
            out = out.display(),
            regents = REGENTS_BIN,
        );
        let path = bin.join("claude");
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        Self { bin, out }
    }

    fn path_env(&self) -> (&'static str, String) {
        let inherited = std::env::var("PATH").unwrap_or_default();
        ("PATH", format!("{}:{inherited}", self.bin.display()))
    }

    /// The arguments of the last launch, after it started.
    fn wait_for_args(&self) -> Vec<String> {
        let file = self.out.join("args");
        assert!(
            wait_until(Duration::from_secs(10), || file.is_file()),
            "the fake claude did not start"
        );
        String::from_utf8(fs::read(file).unwrap())
            .unwrap()
            .split_terminator('\0')
            .map(str::to_owned)
            .collect()
    }

    fn pid(&self) -> i32 {
        fs::read_to_string(self.out.join("pid"))
            .unwrap()
            .parse()
            .unwrap()
    }

    /// Makes the next launch post `body` to `#geral` from inside its thread.
    fn post_from_thread(&self, body: &str) {
        fs::write(self.out.join("post"), body).unwrap();
    }

    /// Makes the thread `thread_id` post `body` to `#geral`.
    fn post_from(&self, thread_id: &str, body: &str) {
        fs::write(self.out.join(format!("post-{thread_id}")), body).unwrap();
    }

    /// The JSON output `name` of a command that the fake ran in its thread.
    fn wait_for_output(&self, name: &str) -> Value {
        let file = self.out.join(name);
        assert!(
            wait_until(Duration::from_secs(10), || file.is_file()),
            "the fake claude did not write {name}"
        );
        serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
    }

    /// The JSON result of the post from inside the thread.
    fn wait_for_thread_post(&self) -> Value {
        self.wait_for_output("posted")["result"].clone()
    }

    /// Makes the next launch also post to the workspace `workspace_id`.
    fn post_to_other_workspace(&self, workspace_id: &str) {
        fs::write(self.out.join("other"), workspace_id).unwrap();
    }

    /// Lets the fake finish its turn.
    fn finish_turn(&self) {
        fs::write(self.out.join("go"), "").unwrap();
    }
}

fn process_exists(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn add_workspace(sandbox: &Sandbox, name: &str) -> PathBuf {
    let folder = sandbox.folder(name);
    let added = sandbox.cli(&["workspace", "add", folder.to_str().unwrap()]);
    assert_eq!(added["type"], "workspace_added", "{added}");
    folder
}

fn threads(sandbox: &Sandbox) -> Vec<Value> {
    let listed = sandbox.cli(&["thread", "list"]);
    assert_eq!(listed["type"], "thread_list", "{listed}");
    listed["threads"].as_array().unwrap().clone()
}

fn wait_for_thread_state(sandbox: &Sandbox, state: &str) -> Vec<Value> {
    let mut last = Vec::new();
    let reached = wait_until(Duration::from_secs(10), || {
        last = threads(sandbox);
        last.first().is_some_and(|thread| thread["state"] == state)
    });
    assert!(reached, "the thread did not reach {state}: {last:?}");
    last
}

/// The value that follows `flag` in `args`.
fn flag_value<'a>(args: &'a [String], flag: &str) -> &'a str {
    let index = args
        .iter()
        .position(|arg| arg == flag)
        .unwrap_or_else(|| panic!("no {flag} in {args:?}"));
    &args[index + 1]
}

fn chief_role(folder: &Path) -> String {
    let definition = fs::read_to_string(folder.join(".regents/agents/chief-of-staff.md")).unwrap();
    let body = definition.splitn(3, "+++").nth(2).unwrap();
    body.trim().to_owned()
}

#[test]
fn a_mention_opens_a_hidden_thread_that_ends_done_with_its_session() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, "projeto");
    // Without a default agent, the context messages open no thread (#20).
    sandbox.cli(&["channel", "set-default", "geral", ""]);
    sandbox.cli(&["channel", "post", "geral", "contexto", "anterior"]);
    sandbox.cli(&["channel", "post", "geral", "outra", "mensagem"]);

    let posted = sandbox.cli(&["channel", "post", "geral", "@chief", "olá"]);

    assert_eq!(posted["message"]["mentions"], serde_json::json!(["chief"]));
    assert_eq!(posted["message"]["author"]["kind"], "human", "{posted}");
    let active = threads(&sandbox);
    assert_eq!(active.len(), 1, "{active:?}");
    let thread = &active[0];
    assert_eq!(thread["agent"], "chief");
    assert_eq!(thread["state"], "active");
    assert_eq!(thread["channel"], "geral");
    assert_eq!(thread["origin_message_id"], posted["message"]["id"]);

    let args = fake.wait_for_args();
    assert_eq!(
        flag_value(&args, "--append-system-prompt"),
        chief_role(&folder)
    );
    let prompt = args.last().unwrap();
    for body in ["@chief olá", "contexto anterior", "outra mensagem"] {
        assert!(prompt.contains(body), "prompt without {body:?}: {prompt}");
    }
    let session = flag_value(&args, "--session-id").to_owned();

    // The thread pane is in no tab: the workspace still shows only its root pane.
    let panes = sandbox.api("pane.list", serde_json::json!({}))["panes"].clone();
    assert_eq!(panes.as_array().unwrap().len(), 1, "{panes}");
    let pid = fake.pid();
    assert!(process_exists(pid));

    fake.finish_turn();

    let done = wait_for_thread_state(&sandbox, "done");
    assert_eq!(done[0]["session_id"], session.as_str(), "{done:?}");
    assert!(
        wait_until(Duration::from_secs(10), || !process_exists(pid)),
        "the CLI process {pid} is still running after done"
    );
}

// critério 28.3
#[test]
fn the_initial_prompt_points_at_the_wiki_index_without_its_content() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, "projeto");
    fs::write(
        folder.join(".regents/wiki/index.md"),
        "# Índice\n- segredo-da-wiki\n",
    )
    .unwrap();

    sandbox.cli(&["channel", "post", "geral", "@chief", "olá"]);

    let args = fake.wait_for_args();
    let prompt = args.last().unwrap();
    assert!(
        prompt.contains("A wiki do workspace começa em .regents/wiki/index.md."),
        "{prompt}"
    );
    assert!(!prompt.contains("segredo-da-wiki"), "{prompt}");
    fake.finish_turn();
}

#[test]
fn a_thread_opens_as_a_popup_live_and_shows_its_recorded_output_when_done() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, "projeto");
    sandbox.cli(&["channel", "post", "geral", "@chief", "olá"]);
    fake.wait_for_args();
    let mut listed = Vec::new();
    assert!(
        wait_until(Duration::from_secs(10), || {
            listed = threads(&sandbox);
            listed[0]["agent_status"] == "working"
        }),
        "the thread does not show the live agent state: {listed:?}"
    );

    let opened = sandbox.cli(&["thread", "open", "t1"]);
    let closed = sandbox.api("popup.close", serde_json::json!({}));

    assert_eq!(opened["type"], "ok", "{opened}");
    assert_eq!(closed["type"], "ok", "{closed}");
    assert!(
        process_exists(fake.pid()),
        "closing the popup ended the thread"
    );
    assert_eq!(threads(&sandbox)[0]["state"], "active");

    fake.finish_turn();
    wait_for_thread_state(&sandbox, "done");

    let output = sandbox.cli_output_in(&folder, &["thread", "output", "t1"]);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("saida da thread"), "{text}");
    let reopened = sandbox.cli(&["thread", "open", "t1"]);
    assert_eq!(reopened["type"], "ok", "{reopened}");
    // A thread popup replaces the output popup.
    let replaced = sandbox.cli(&["thread", "open", "t1"]);
    assert_eq!(replaced["type"], "ok", "{replaced}");
    let missing = sandbox.cli_error(&["thread", "open", "t9"]);
    assert_eq!(missing["code"], "thread_not_found", "{missing}");
}

#[test]
fn a_mention_of_an_unknown_agent_is_ignored() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    add_workspace(&sandbox, "projeto");

    let posted = sandbox.cli(&["channel", "post", "geral", "@ninguem", "oi"]);

    assert_eq!(posted["type"], "channel_message_posted", "{posted}");
    assert_eq!(posted["message"].get("mentions"), None, "{posted}");
    assert_eq!(threads(&sandbox), Vec::<Value>::new());
}

#[test]
fn agent_list_shows_the_agents_of_the_workspace() {
    let sandbox = Sandbox::new();
    let _server = sandbox.start_server();
    let folder = add_workspace(&sandbox, "projeto");
    fs::write(
        folder.join(".regents/agents/reviewer.md"),
        "+++\nname = \"reviewer\"\ncli = \"codex\"\nmodel = \"gpt-5\"\n+++\nVocê revisa código.\n",
    )
    .unwrap();

    let listed = sandbox.cli(&["agent", "list"]);

    assert_eq!(listed["type"], "agent_definition_list", "{listed}");
    let agents = listed["agents"].as_array().unwrap();
    let summary: Vec<(Value, Value, Value)> = agents
        .iter()
        .map(|agent| {
            (
                agent["name"].clone(),
                agent["cli"].clone(),
                agent["reserved"].clone(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("chief".into(), "claude".into(), true.into()),
            ("reviewer".into(), "codex".into(), false.into()),
        ]
    );
    assert_eq!(agents[1]["model"], "gpt-5");
}

#[test]
fn the_thread_registry_survives_a_restart() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let server = sandbox.start_server_with_env(&[fake.path_env()]);
    add_workspace(&sandbox, "projeto");
    sandbox.cli(&["channel", "post", "geral", "@chief", "olá"]);
    fake.wait_for_args();
    fake.finish_turn();
    let before = wait_for_thread_state(&sandbox, "done");
    sandbox.stop_server(server);

    let _server = sandbox.start_server_with_env(&[fake.path_env()]);

    assert_eq!(threads(&sandbox), before);
}

// Before #18 no post of a thread opened a thread. Now a thread delegates
// to another agent, but a mention of its own agent opens nothing.
#[test]
fn a_mention_of_its_own_agent_posted_from_a_thread_opens_no_thread() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    fake.post_from_thread("@chief pode continuar");
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    add_workspace(&sandbox, "projeto");

    sandbox.cli(&["channel", "post", "geral", "@chief", "olá"]);
    let from_thread = fake.wait_for_thread_post();

    let thread_id = threads(&sandbox)[0]["id"].clone();
    assert_eq!(
        from_thread["message"]["origin_thread_id"], thread_id,
        "{from_thread}"
    );
    assert_eq!(
        from_thread["message"]["mentions"],
        serde_json::json!(["chief"])
    );
    fake.finish_turn();
    let after = wait_for_thread_state(&sandbox, "done");
    assert_eq!(
        after.len(),
        1,
        "a post from a thread opened a thread: {after:?}"
    );
}

#[test]
fn a_thread_posts_as_its_agent_and_reads_the_channel_history() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    fake.post_from_thread("oi");
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    // `workspace add` does not focus: `projeto`, added first, stays active.
    add_workspace(&sandbox, "projeto");
    let other = sandbox.folder("outro");
    let added = sandbox.cli(&["workspace", "add", other.to_str().unwrap()]);
    fake.post_to_other_workspace(added["workspace"]["workspace_id"].as_str().unwrap());

    sandbox.cli(&["channel", "post", "geral", "@chief", "olá"]);
    let from_thread = fake.wait_for_thread_post();
    let refused = fake.wait_for_output("refused");
    let elsewhere = fake.wait_for_output("elsewhere");
    let read = fake.wait_for_output("read")["result"].clone();

    let thread_id = threads(&sandbox)[0]["id"].clone();
    let message = &from_thread["message"];
    assert_eq!(
        message["author"],
        serde_json::json!({"kind": "agent", "id": "chief"})
    );
    assert_eq!(message["origin_thread_id"], thread_id, "{from_thread}");
    assert_eq!(
        refused["error"]["code"], "invalid_thread_credential",
        "{refused}"
    );
    assert_eq!(
        elsewhere["error"]["code"], "invalid_thread_credential",
        "a credential is valid only in the workspace of its thread: {elsewhere}"
    );
    let bodies: Vec<&Value> = read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| &message["body"])
        .collect();
    assert_eq!(bodies, ["@chief olá", "oi"], "{read}");
    fake.finish_turn();
}

// Ticket #20: the default agent of a channel.

// critério 20.1
#[test]
fn in_geral_a_message_without_a_mention_opens_a_thread_of_the_chief_of_staff() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    add_workspace(&sandbox, "projeto");

    let posted = sandbox.cli(&["channel", "post", "geral", "bom", "dia"]);

    assert_eq!(posted["message"].get("mentions"), None, "{posted}");
    let opened = threads(&sandbox);
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert_eq!(opened[0]["agent"], "chief");
    assert_eq!(opened[0]["channel"], "geral");
    assert_eq!(opened[0]["origin_message_id"], posted["message"]["id"]);
    let args = fake.wait_for_args();
    let prompt = args.last().unwrap();
    assert!(prompt.contains("bom dia"), "{prompt}");
    assert!(prompt.contains("agente padrão"), "{prompt}");
}

// critério 20.2
#[test]
fn in_a_channel_without_a_default_agent_a_message_without_a_mention_is_only_a_record() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    add_workspace(&sandbox, "projeto");
    sandbox.cli(&["channel", "create", "deploy"]);

    sandbox.cli(&["channel", "post", "deploy", "só", "registro"]);

    assert_eq!(threads(&sandbox), Vec::<Value>::new());
    let read = sandbox.cli(&["channel", "read", "deploy"]);
    let bodies: Vec<&str> = read["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["body"].as_str().unwrap())
        .collect();
    assert_eq!(bodies, ["só registro"]);
}

// critério 20.3
#[test]
fn set_default_changes_the_routing_and_an_empty_agent_removes_the_default_agent() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    add_workspace(&sandbox, "projeto");
    sandbox.cli(&["channel", "create", "deploy"]);

    let unknown = sandbox.cli_error(&["channel", "set-default", "deploy", "ninguem"]);
    assert_eq!(unknown["code"], "agent_not_found", "{unknown}");
    let set = sandbox.cli(&["channel", "set-default", "deploy", "chief"]);
    assert_eq!(set["type"], "channel_default_agent_set", "{set}");
    assert_eq!(set["channel"], "deploy");
    assert_eq!(set["default_agent"], "chief");
    let routed = sandbox.cli(&["channel", "post", "deploy", "com", "padrão"]);

    let opened = threads(&sandbox);
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert_eq!(opened[0]["agent"], "chief");
    assert_eq!(opened[0]["channel"], "deploy");
    assert_eq!(opened[0]["origin_message_id"], routed["message"]["id"]);

    let removed = sandbox.cli(&["channel", "set-default", "geral", ""]);
    assert_eq!(removed["type"], "channel_default_agent_set", "{removed}");
    assert_eq!(removed.get("default_agent"), None, "{removed}");
    sandbox.cli(&["channel", "post", "geral", "sem", "padrão"]);

    let opened = threads(&sandbox);
    assert_eq!(opened.len(), 1, "a message opened a thread: {opened:?}");
    assert_eq!(
        sandbox.cli(&["channel", "read", "geral"])["messages"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

// critério 20.4
#[test]
fn a_message_with_a_mention_ignores_the_default_agent() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, "projeto");
    fs::write(
        folder.join(".regents/agents/reviewer.md"),
        "+++\nname = \"reviewer\"\ncli = \"claude\"\n+++\nVocê revisa código.\n",
    )
    .unwrap();

    let posted = sandbox.cli(&["channel", "post", "geral", "@reviewer", "olha", "isto"]);

    assert_eq!(
        posted["message"]["mentions"],
        serde_json::json!(["reviewer"])
    );
    let opened = threads(&sandbox);
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert_eq!(opened[0]["agent"], "reviewer");
}

// Ticket #18: delegation between agents.

fn add_claude_agent(folder: &Path, name: &str) {
    fs::write(
        folder.join(format!(".regents/agents/{name}.md")),
        format!("+++\nname = \"{name}\"\ncli = \"claude\"\n+++\nVocê é {name}.\n"),
    )
    .unwrap();
}

/// The threads of the workspace, oldest first, once there are `count`.
fn wait_for_threads(sandbox: &Sandbox, count: usize) -> Vec<Value> {
    let mut last = Vec::new();
    let reached = wait_until(Duration::from_secs(10), || {
        last = threads(sandbox);
        last.len() >= count
    });
    assert!(
        reached,
        "the workspace did not reach {count} threads: {last:?}"
    );
    let mut oldest_first = last;
    oldest_first.sort_by_key(|thread| thread["id"].as_str().unwrap().to_owned());
    oldest_first
}

// critério 18.1
#[test]
fn a_mention_posted_by_an_agent_opens_a_thread_of_the_other_agent_at_depth_2() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    fake.post_from("t1", "@b faça X");
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, "projeto");
    add_claude_agent(&folder, "a");
    add_claude_agent(&folder, "b");

    sandbox.cli(&["channel", "post", "geral", "@a", "olá"]);
    let from_thread = fake.wait_for_thread_post();

    assert_eq!(
        from_thread["message"]["origin_thread_id"], "t1",
        "{from_thread}"
    );
    let opened = wait_for_threads(&sandbox, 2);
    assert_eq!(opened.len(), 2, "{opened:?}");
    let (opener, delegated) = (&opened[0], &opened[1]);
    assert_eq!(
        (&opener["agent"], &opener["depth"]),
        (&"a".into(), &1.into())
    );
    assert_eq!(opener.get("opener_thread_id"), None, "{opener}");
    assert_eq!(delegated["agent"], "b");
    assert_eq!(delegated["opener_thread_id"], "t1");
    assert_eq!(delegated["depth"], 2);
    assert_eq!(delegated["channel"], "geral");
    assert_eq!(delegated["origin_message_id"], from_thread["message"]["id"]);
    fake.finish_turn();
}

// critério 18.2
#[test]
fn thread_get_shows_the_whole_delegation_chain() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    fake.post_from("t1", "@b faça X");
    fake.post_from("t2", "@c faça Y");
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, "projeto");
    for name in ["a", "b", "c"] {
        add_claude_agent(&folder, name);
    }

    sandbox.cli(&["channel", "post", "geral", "@a", "olá"]);
    wait_for_threads(&sandbox, 3);

    let got = sandbox.cli(&["thread", "get", "t3"]);

    assert_eq!(got["type"], "thread_info", "{got}");
    assert_eq!(got["thread"]["id"], "t3");
    let chain: Vec<(Value, Value, Value)> = got["chain"]
        .as_array()
        .unwrap()
        .iter()
        .map(|thread| {
            (
                thread["id"].clone(),
                thread["agent"].clone(),
                thread["depth"].clone(),
            )
        })
        .collect();
    assert_eq!(
        chain,
        [
            ("t1".into(), "a".into(), 1.into()),
            ("t2".into(), "b".into(), 2.into()),
            ("t3".into(), "c".into(), 3.into()),
        ]
    );
    assert_eq!(got["chain"][2]["opener_thread_id"], "t2");
    let missing = sandbox.cli_error(&["thread", "get", "t9"]);
    assert_eq!(missing["code"], "thread_not_found", "{missing}");
    fake.finish_turn();
}

// critério 18.3
#[test]
fn a_chain_past_the_maximum_depth_opens_no_thread_and_posts_a_system_message() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    fake.post_from("t1", "@b faça X");
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, "projeto");
    add_claude_agent(&folder, "a");
    add_claude_agent(&folder, "b");
    let manifest = folder.join(".regents/workspace.toml");
    let toml = fs::read_to_string(&manifest)
        .unwrap()
        .replace("max_delegation_depth = 3", "max_delegation_depth = 1");
    // A rename: the folder check never reads a half-written manifest.
    let staged = folder.join(".regents/workspace.toml.tmp");
    fs::write(&staged, toml).unwrap();
    fs::rename(&staged, &manifest).unwrap();

    sandbox.cli(&["channel", "post", "geral", "@a", "olá"]);
    fake.wait_for_thread_post();

    let mut system = Vec::new();
    assert!(
        wait_until(Duration::from_secs(10), || {
            system = sandbox.cli(&["channel", "read", "geral"])["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["author"]["kind"] == "system")
                .cloned()
                .collect();
            !system.is_empty()
        }),
        "no system message"
    );
    let body = system[0]["body"].as_str().unwrap();
    assert!(body.contains("max_delegation_depth"), "{body}");
    assert!(body.contains("profundidade 2"), "{body}");
    assert_eq!(system[0]["origin_thread_id"], "t1", "{system:?}");
    let opened = threads(&sandbox);
    assert_eq!(
        opened.len(),
        1,
        "a chain past the maximum opened a thread: {opened:?}"
    );
    assert_eq!(opened[0]["agent"], "a");
    fake.finish_turn();
}

// critério 18.3: a ping-pong a -> b -> a -> b, each mention to an agent with
// an active thread in the channel, opens new threads and stops at the
// maximum depth. A delegated mention never waits for an active thread (#17).
#[test]
fn a_ping_pong_between_two_active_threads_stops_at_the_maximum_depth() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    fake.post_from("t1", "@b revise");
    fake.post_from("t2", "@a corrigido?");
    fake.post_from("t3", "@b de novo");
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, "projeto");
    add_claude_agent(&folder, "a");
    add_claude_agent(&folder, "b");

    sandbox.cli(&["channel", "post", "geral", "@a", "olá"]);

    let opened = wait_for_threads(&sandbox, 3);
    let chain: Vec<(Value, Value, Value)> = opened
        .iter()
        .map(|thread| {
            (
                thread["agent"].clone(),
                thread["depth"].clone(),
                thread.get("opener_thread_id").cloned().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        chain,
        [
            ("a".into(), 1.into(), Value::Null),
            ("b".into(), 2.into(), "t1".into()),
            ("a".into(), 3.into(), "t2".into()),
        ]
    );
    let mut system = Vec::new();
    assert!(
        wait_until(Duration::from_secs(10), || {
            system = sandbox.cli(&["channel", "read", "geral"])["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["author"]["kind"] == "system")
                .cloned()
                .collect();
            !system.is_empty()
        }),
        "the ping-pong did not stop with a system message"
    );
    let body = system[0]["body"].as_str().unwrap();
    assert!(body.contains("profundidade 4"), "{body}");
    assert_eq!(system[0]["origin_thread_id"], "t3", "{system:?}");
    assert_eq!(threads(&sandbox).len(), 3);
    fake.finish_turn();
}

/// Restart (#19): a thread whose CLI runs, an `@chief` mention of
/// `#geral`, when the server stops. The new server has interrupted it.
/// The result is the new server, the thread, and its CLI arguments.
fn interrupted_thread(
    sandbox: &Sandbox,
    fake: &FakeClaude,
) -> (regents_support::SpawnedServer, Value, Vec<String>) {
    let server = sandbox.start_server_with_env(&[fake.path_env()]);
    add_workspace(sandbox, "projeto");
    sandbox.cli(&["channel", "post", "geral", "@chief", "olá"]);
    let args = fake.wait_for_args();
    if fake.out.join("post").exists() {
        // The read is the last command after the post of the thread.
        fake.wait_for_output("read");
    }
    sandbox.stop_server(server);
    fs::remove_file(fake.out.join("args")).unwrap();

    let server = sandbox.start_server_with_env(&[fake.path_env()]);

    let thread = wait_for_thread_state(sandbox, "interrupted")[0].clone();
    (server, thread, args)
}

/// Bodies of the system messages of `#geral`.
fn system_bodies(sandbox: &Sandbox) -> Vec<String> {
    sandbox.cli(&["channel", "read", "geral"])["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["author"]["kind"] == "system")
        .map(|message| message["body"].as_str().unwrap().to_owned())
        .collect()
}

/// A claude transcript of `session`, so the CLI can resume it.
fn write_transcript(sandbox: &Sandbox, session: &str) {
    let project = sandbox.base.join("home/.claude/projects/-projeto");
    fs::create_dir_all(&project).unwrap();
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/regents/claude-2.1.332/one-turn.jsonl"
    );
    fs::copy(fixture, project.join(format!("{session}.jsonl"))).unwrap();
}

// critério 19.1
#[test]
fn an_active_thread_is_interrupted_by_a_restart_with_a_system_message() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);

    let (_server, thread, _) = interrupted_thread(&sandbox, &fake);

    assert_eq!(thread["id"], "t1");
    assert_eq!(thread["end_reason"], "the server that ran it stopped");
    assert_eq!(
        system_bodies(&sandbox),
        ["a thread de @chief foi interrompida: the server that ran it stopped"]
    );
}

// critério 19.2
#[test]
fn thread_resume_returns_an_interrupted_thread_to_active_with_its_session() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let (_server, _, first) = interrupted_thread(&sandbox, &fake);
    let session = flag_value(&first, "--session-id").to_owned();
    write_transcript(&sandbox, &session);

    let resumed = sandbox.cli(&["thread", "resume", "t1"]);

    assert_eq!(resumed["thread"]["id"], "t1", "{resumed}");
    assert_eq!(resumed["thread"]["state"], "active", "{resumed}");
    assert_eq!(resumed["thread"]["session_id"], session.as_str());
    assert_eq!(resumed["thread"]["turn"], 1);
    let args = fake.wait_for_args();
    assert_eq!(args[..2], ["--resume", session.as_str()], "{args:?}");
    assert!(
        args.last().unwrap().contains("interrompeu"),
        "{:?}",
        args.last()
    );
    assert_eq!(
        system_bodies(&sandbox).last().map(String::as_str),
        Some("a thread t1 de @chief foi retomada")
    );
    assert_eq!(threads(&sandbox).len(), 1, "no new thread");
    let again = sandbox.cli_error(&["thread", "resume", "t1"]);
    assert_eq!(again["code"], "thread_not_interrupted", "{again}");
}

// critério 19.3
#[test]
fn no_interrupted_thread_resumes_without_an_explicit_action() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let (server, _, first) = interrupted_thread(&sandbox, &fake);
    write_transcript(&sandbox, flag_value(&first, "--session-id"));

    // A loose mention of its agent opens a new thread, and another restart
    // resumes nothing.
    sandbox.cli(&["channel", "post", "geral", "@chief", "outra"]);
    let args = fake.wait_for_args();
    assert_eq!(args[0], "--session-id", "{args:?}");
    sandbox.stop_server(server);
    fs::remove_file(fake.out.join("args")).unwrap();
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let mut listed = Vec::new();
    assert!(wait_until(Duration::from_secs(10), || {
        listed = threads(&sandbox);
        listed.iter().all(|thread| thread["state"] == "interrupted")
    }));

    assert_eq!(listed.len(), 2, "{listed:?}");

    std::thread::sleep(Duration::from_millis(500));
    assert!(!fake.out.join("args").exists(), "a CLI started");
    assert!(
        threads(&sandbox)
            .iter()
            .all(|thread| thread["state"] == "interrupted"),
        "{listed:?}"
    );
}

// critério 19.4
#[test]
fn the_queue_survives_a_restart_and_runs_after_it() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, "projeto");
    add_claude_agent(&folder, "a");
    add_claude_agent(&folder, "b");
    let manifest = folder.join(".regents/workspace.toml");
    let limited = fs::read_to_string(&manifest)
        .unwrap()
        .replace("max_active_threads = 3", "max_active_threads = 1");
    fs::write(&manifest, limited).unwrap();
    sandbox.cli(&["channel", "post", "geral", "@a", "um"]);
    fake.wait_for_args();
    sandbox.cli(&["channel", "post", "geral", "@b", "dois"]);
    let before = wait_for_threads(&sandbox, 2);
    assert_eq!(before[1]["state"], "queued", "{before:?}");
    sandbox.stop_server(server);
    fs::remove_file(fake.out.join("args")).unwrap();

    let _server = sandbox.start_server_with_env(&[fake.path_env()]);

    let args = fake.wait_for_args();
    assert!(args.last().unwrap().contains("dois"), "{args:?}");
    let after = wait_for_threads(&sandbox, 2);
    assert_eq!(
        (&after[0]["state"], &after[1]["state"]),
        (&"interrupted".into(), &"active".into()),
        "{after:?}"
    );
    assert_eq!(after[1]["session_id"], before[1]["session_id"]);
}

// critério 19.5
#[test]
fn a_threaded_reply_to_a_message_of_an_interrupted_thread_resumes_it() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    fake.post_from_thread("primeira parte");
    let (_server, _, first) = interrupted_thread(&sandbox, &fake);
    let session = flag_value(&first, "--session-id").to_owned();
    write_transcript(&sandbox, &session);
    let posted = fake.wait_for_thread_post();
    let id = posted["message"]["id"].to_string();

    sandbox.cli(&["channel", "post", "--reply-to", &id, "geral", "continue"]);

    let args = fake.wait_for_args();
    assert_eq!(args[..2], ["--resume", session.as_str()], "{args:?}");
    assert!(args.last().unwrap().contains("continue"), "{args:?}");
    let listed = threads(&sandbox);
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["state"], "active");
    assert_eq!(listed[0]["turn"], 1);
}

// Ticket #21: agent management and the privileges of the Chief of Staff.

// critério 21.1
#[test]
fn a_human_creates_an_agent_and_agent_list_shows_it() {
    let sandbox = Sandbox::new();
    let _server = sandbox.start_server();
    add_workspace(&sandbox, "projeto");

    let created = sandbox.cli(&[
        "agent",
        "create",
        "reviewer",
        "--cli",
        "codex",
        "--model",
        "gpt-5",
        "--role",
        "Você revisa código.",
    ]);

    assert_eq!(created["type"], "agent_definition_created", "{created}");
    let listed = sandbox.cli(&["agent", "list"]);
    let reviewer = listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["name"] == "reviewer")
        .unwrap_or_else(|| panic!("no reviewer in {listed}"))
        .clone();
    assert_eq!(reviewer["cli"], "codex");
    assert_eq!(reviewer["model"], "gpt-5");
    assert_eq!(reviewer["reserved"], false);
}

// critério 21.2
#[test]
fn a_thread_of_the_chief_of_staff_creates_a_channel() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    fs::write(fake.out.join("create-t1"), "deploy").unwrap();
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    add_workspace(&sandbox, "projeto");

    // `#geral` routes a message without a mention to the Chief of Staff.
    sandbox.cli(&["channel", "post", "geral", "crie o canal deploy"]);
    let created = fake.wait_for_output("created");

    assert_eq!(created["result"]["type"], "channel_created", "{created}");
    assert_eq!(created["result"]["channel"], "deploy");
    assert_eq!(threads(&sandbox)[0]["agent"], "chief");
    let read = sandbox.cli(&["channel", "read", "deploy"]);
    assert_eq!(read["type"], "channel_messages", "{read}");
    fake.finish_turn();
}

// critério 21.3
#[test]
fn a_thread_of_a_common_agent_that_creates_a_channel_is_told_to_ask_the_chief_of_staff() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    fs::write(fake.out.join("create-t1"), "deploy").unwrap();
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, "projeto");
    add_claude_agent(&folder, "reviewer");

    sandbox.cli(&[
        "channel",
        "post",
        "geral",
        "@reviewer",
        "crie o canal deploy",
    ]);
    let refused = fake.wait_for_output("created");

    assert_eq!(
        refused["error"]["code"], "structure_command_denied",
        "{refused}"
    );
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("Ask the Chief of Staff (@chief)"),
        "{message}"
    );
    // The agent reads the message: "you" would name the agent itself.
    assert!(
        message.contains("only the human user and the Chief of Staff (@chief)"),
        "{message}"
    );
    assert_eq!(
        sandbox.cli_error(&["channel", "read", "deploy"])["code"],
        "channel_not_found"
    );
    fake.finish_turn();
}

// `wiki add` is a structure command (#21, #28): a common agent is refused.
#[test]
fn a_thread_of_a_common_agent_that_adds_a_wiki_source_is_told_to_ask_the_chief_of_staff() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    fs::write(fake.out.join("wiki-t1"), "https://example.com").unwrap();
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, "projeto");
    add_claude_agent(&folder, "reviewer");

    sandbox.cli(&[
        "channel",
        "post",
        "geral",
        "@reviewer",
        "ingere example.com",
    ]);
    let refused = fake.wait_for_output("wiki-added");

    assert_eq!(
        refused["error"]["code"], "structure_command_denied",
        "{refused}"
    );
    assert_eq!(
        fs::read_dir(folder.join(".regents/wiki/raw"))
            .unwrap()
            .count(),
        0
    );
    fake.finish_turn();
}

// critério 21.4
#[test]
fn removing_the_chief_of_staff_is_refused() {
    let sandbox = Sandbox::new();
    let _server = sandbox.start_server();
    add_workspace(&sandbox, "projeto");

    let refused = sandbox.cli_error(&["agent", "remove", "chief"]);

    assert_eq!(refused["code"], "agent_reserved", "{refused}");
    let listed = sandbox.cli(&["agent", "list"]);
    assert_eq!(listed["agents"][0]["name"], "chief", "{listed}");
}

// critério 21.5
#[test]
fn the_user_docs_say_that_the_chief_of_staff_check_is_no_security_boundary() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/next/website/src/content/docs");
    let concepts = fs::read_to_string(root.join("concepts.mdx")).unwrap();

    assert!(
        concepts.contains("## Chief of Staff")
            && concepts.contains("not a security boundary")
            && concepts.contains("REGENTS_THREAD_TOKEN"),
        "concepts.mdx must document the limit of the Chief of Staff check"
    );
}

// Ticket #25: the agent library.

/// Writes `<config dir>/agents/<name>.md`, a library agent.
fn add_library_agent(sandbox: &Sandbox, name: &str, role: &str) -> PathBuf {
    let dir = sandbox.registry_file().with_file_name("agents");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.md"));
    fs::write(
        &path,
        format!("+++\nname = \"{name}\"\ncli = \"codex\"\nmodel = \"gpt-5\"\n+++\n{role}\n"),
    )
    .unwrap();
    path
}

fn workspace_agent(sandbox: &Sandbox, name: &str) -> Option<Value> {
    let listed = sandbox.cli(&["agent", "list"]);
    assert_eq!(listed["type"], "agent_definition_list", "{listed}");
    listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["name"] == name)
        .cloned()
}

// critério 25.1
#[test]
fn agent_library_list_shows_the_agents_of_the_library() {
    let sandbox = Sandbox::new();
    add_library_agent(&sandbox, "reviewer", "Você revisa código.");
    add_library_agent(&sandbox, "writer", "Você escreve docs.");
    let _server = sandbox.start_server();

    let listed = sandbox.cli(&["agent", "library", "list"]);

    assert_eq!(listed["type"], "agent_definition_library_list", "{listed}");
    let names: Vec<_> = listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| agent["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["reviewer", "writer"], "{listed}");
    assert_eq!(listed["agents"][0]["cli"], "codex");
}

// critério 25.2
#[test]
fn add_from_library_copies_the_definition_into_the_workspace() {
    let sandbox = Sandbox::new();
    add_library_agent(&sandbox, "reviewer", "Você revisa código.");
    let _server = sandbox.start_server();
    let folder = add_workspace(&sandbox, "projeto");

    let added = sandbox.cli(&["agent", "add-from-library", "reviewer"]);

    assert_eq!(added["type"], "agent_definition_created", "{added}");
    let reviewer = workspace_agent(&sandbox, "reviewer").expect("reviewer in the workspace");
    assert_eq!(
        (&reviewer["cli"], &reviewer["model"]),
        (&"codex".into(), &"gpt-5".into())
    );
    let copy = fs::read_to_string(folder.join(".regents/agents/reviewer.md")).unwrap();
    assert!(copy.contains("Você revisa código."), "{copy}");
}

// critério 25.3
#[test]
fn an_edit_of_the_library_does_not_change_the_copy_in_the_workspace() {
    let sandbox = Sandbox::new();
    let library_file = add_library_agent(&sandbox, "reviewer", "Você revisa código.");
    let _server = sandbox.start_server();
    let folder = add_workspace(&sandbox, "projeto");
    sandbox.cli(&["agent", "add-from-library", "reviewer"]);
    let copy = folder.join(".regents/agents/reviewer.md");
    let before = fs::read_to_string(&copy).unwrap();

    fs::write(
        &library_file,
        "+++\nname = \"reviewer\"\ncli = \"claude\"\n+++\nPapel novo.\n",
    )
    .unwrap();

    assert_eq!(fs::read_to_string(&copy).unwrap(), before);
    let reviewer = workspace_agent(&sandbox, "reviewer").unwrap();
    assert_eq!(
        (&reviewer["cli"], &reviewer["model"]),
        (&"codex".into(), &"gpt-5".into())
    );
    let library = sandbox.cli(&["agent", "library", "list"]);
    assert_eq!(library["agents"][0]["cli"], "claude", "{library}");
}

// critério 25.4
#[test]
fn add_from_library_refuses_a_name_that_the_workspace_has() {
    let sandbox = Sandbox::new();
    add_library_agent(&sandbox, "reviewer", "Você revisa código.");
    add_library_agent(&sandbox, "chief", "Outro chefe.");
    let _server = sandbox.start_server();
    let folder = add_workspace(&sandbox, "projeto");
    add_claude_agent(&folder, "reviewer");

    for name in ["reviewer", "chief"] {
        let refused = sandbox.cli_error(&["agent", "add-from-library", name]);
        assert_eq!(refused["code"], "agent_exists", "{name}: {refused}");
    }
    assert_eq!(
        workspace_agent(&sandbox, "reviewer").unwrap()["cli"],
        "claude"
    );
    assert_eq!(
        workspace_agent(&sandbox, "chief").unwrap()["reserved"],
        true
    );
}

// Spec #1: `add-from-library` is a structure command (guard of #21). The CLI
// sends the thread credential, and the server refuses a credential that is not valid.
#[test]
fn add_from_library_with_an_invalid_thread_credential_copies_nothing() {
    let sandbox = Sandbox::new();
    add_library_agent(&sandbox, "reviewer", "Você revisa código.");
    let _server = sandbox.start_server();
    let folder = add_workspace(&sandbox, "projeto");

    let output = sandbox.cli_output_with_env(
        &folder,
        &["agent", "add-from-library", "reviewer"],
        &[
            ("REGENTS_THREAD_ID", "t1"),
            ("REGENTS_THREAD_TOKEN", "errado"),
        ],
    );

    assert!(!output.status.success(), "{output:?}");
    let response: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(
        response["error"]["code"], "invalid_thread_credential",
        "{response}"
    );
    assert!(!folder.join(".regents/agents/reviewer.md").exists());
}

/// The pane `pane_id` when it is in the layout of a tab.
fn layout_pane(sandbox: &Sandbox, pane_id: &str) -> Option<Value> {
    sandbox.api("pane.list", serde_json::json!({}))["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["pane_id"] == pane_id && pane["tab_id"] != "")
        .cloned()
}

/// Pin (#27): an `@chief` mention of `#geral` whose CLI runs. The result is
/// the public pane ID of the thread.
fn running_thread(sandbox: &Sandbox, fake: &FakeClaude) -> String {
    add_workspace(sandbox, "projeto");
    sandbox.cli(&["channel", "post", "geral", "@chief", "olá"]);
    fake.wait_for_args();
    let pane_id = threads(sandbox)[0]["pane_id"].as_str().unwrap().to_owned();
    assert!(
        layout_pane(sandbox, &pane_id).is_none(),
        "a thread starts in the background"
    );
    pane_id
}

// critério 27.1
#[test]
fn thread_pin_moves_the_terminal_of_the_thread_into_the_layout_without_a_restart() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let pane_id = running_thread(&sandbox, &fake);
    let pid = fake.pid();
    sandbox.cli(&["thread", "open", "t1"]);

    let pinned = sandbox.cli(&["thread", "pin", "t1"]);

    assert_eq!(pinned["thread"]["pane_id"], pane_id.as_str(), "{pinned}");
    let pane = layout_pane(&sandbox, &pane_id)
        .unwrap_or_else(|| panic!("pane {pane_id} is not in the layout"));
    assert_eq!(pane["focused"], true, "{pane}");
    assert_eq!(pane["label"], "@chief · t1", "{pane}");
    // The fake writes its PID when it starts.
    assert_eq!(fake.pid(), pid, "the CLI started again");
    assert!(process_exists(pid), "the pin stopped the CLI");
    let output = sandbox.api(
        "pane.read",
        serde_json::json!({"pane_id": pane_id, "source": "recent"}),
    );
    assert!(
        output["read"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("saida da thread")),
        "{output}"
    );
}

// critério 27.2
#[test]
fn a_pinned_thread_keeps_its_id_and_its_state_in_the_thread_index() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let pane_id = running_thread(&sandbox, &fake);
    let before = threads(&sandbox);

    sandbox.cli(&["thread", "pin", "t1"]);

    let after = threads(&sandbox);
    assert_eq!(after.len(), 1, "{after:?}");
    for field in ["id", "state", "agent", "channel", "pane_id", "session_id"] {
        assert_eq!(after[0][field], before[0][field], "{field}: {after:?}");
    }
    assert_eq!(after[0]["state"], "active");
    // The same thread: its turn ends it done, and its pane closes.
    fake.finish_turn();
    wait_for_thread_state(&sandbox, "done");
    assert!(
        wait_until(Duration::from_secs(10), || layout_pane(&sandbox, &pane_id)
            .is_none()),
        "the pane of the done thread is still in the layout"
    );
}

// critério 27.3: the pane comes back with the session of herdr; the thread
// is interrupted (#19), so its pane is a shell until `thread resume`.
#[test]
fn a_pinned_thread_comes_back_in_the_layout_after_a_restart() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let server = sandbox.start_server_with_env(&[fake.path_env()]);
    running_thread(&sandbox, &fake);
    sandbox.cli(&["thread", "pin", "t1"]);
    sandbox.stop_server(server);
    fs::remove_file(fake.out.join("args")).unwrap();

    let _server = sandbox.start_server_with_env(&[fake.path_env()]);

    let thread = wait_for_thread_state(&sandbox, "interrupted")[0].clone();
    assert_eq!(thread["id"], "t1", "{thread}");
    let panes = sandbox.api("pane.list", serde_json::json!({}))["panes"].clone();
    let restored = panes
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["label"] == "@chief · t1")
        .unwrap_or_else(|| panic!("the pinned pane did not come back: {panes}"));
    assert_ne!(restored["tab_id"], "", "{restored}");
    assert!(
        !wait_until(Duration::from_secs(1), || fake.out.join("args").exists()),
        "the restore started the CLI of an interrupted thread"
    );
}
