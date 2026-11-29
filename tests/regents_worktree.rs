//! Worktree isolation (ticket #24): a thread of an agent with `isolation =
//! "worktree"`, in a workspace that is a git repository, runs in its own git
//! worktree. The tests put a fake `claude` on the server `PATH`.

#![cfg(unix)]

mod regents_support;
pub mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use regents_support::{wait_until, Sandbox, REGENTS_BIN};
use serde_json::Value;

/// A fake `claude` CLI. Each launch appends its working directory to
/// `cwds-<thread id>`, writes `linha de <thread id>` over `notes.txt` in it,
/// saves its arguments to `args-<thread id>` (one per line), posts the
/// contents of `post-<thread id>` to `#geral` and reads `#geral` to
/// `read-<thread id>` when that file exists, and reports `working`. It finishes its turn when `go-<thread id>` exists,
/// then stays alive as an interactive CLI does.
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
id="$REGENTS_THREAD_ID"
printf '%s\n' "$@" > "$out/args-$id"
printf 'linha de %s\n' "$id" > notes.txt
if [ -f "$out/post-$id" ]; then
  '{regents}' channel post geral "$(cat "$out/post-$id")" > "$out/posted-$id.tmp"
  '{regents}' channel read geral > "$out/read-$id"
  mv "$out/posted-$id.tmp" "$out/posted-$id"
fi
pwd -P >> "$out/cwds-$id"
'{regents}' pane report-agent "$HERDR_PANE_ID" --source custom:fake-claude --agent claude --state working > /dev/null
while [ ! -f "$out/go-$id" ]; do sleep 0.05; done
rm -f "$out/go-$id"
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

    /// The working directories of the launches of `thread_id`, once there
    /// are `count`.
    fn wait_for_cwds(&self, thread_id: &str, count: usize) -> Vec<PathBuf> {
        let file = self.out.join(format!("cwds-{thread_id}"));
        let read = || -> Vec<PathBuf> {
            fs::read_to_string(&file)
                .unwrap_or_default()
                .lines()
                .map(PathBuf::from)
                .collect()
        };
        assert!(
            wait_until(Duration::from_secs(10), || read().len() >= count),
            "{thread_id} did not start {count} times: {:?}",
            read()
        );
        read()
    }

    fn args(&self, thread_id: &str) -> Vec<String> {
        fs::read_to_string(self.out.join(format!("args-{thread_id}")))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn post_from(&self, thread_id: &str, body: &str) {
        fs::write(self.out.join(format!("post-{thread_id}")), body).unwrap();
    }

    fn wait_for_post(&self, thread_id: &str) -> Value {
        let file = self.out.join(format!("posted-{thread_id}"));
        assert!(
            wait_until(Duration::from_secs(10), || file.is_file()),
            "{thread_id} did not post"
        );
        serde_json::from_slice::<Value>(&fs::read(file).unwrap()).unwrap()["result"].clone()
    }

    /// The `channel read geral` result of `thread_id`, after its post.
    fn read_result(&self, thread_id: &str) -> Value {
        let read = fs::read(self.out.join(format!("read-{thread_id}"))).unwrap();
        serde_json::from_slice::<Value>(&read).unwrap()["result"].clone()
    }

    fn finish_turn(&self, thread_id: &str) {
        fs::write(self.out.join(format!("go-{thread_id}")), "").unwrap();
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// A workspace whose folder is a git repository with `notes.txt` committed,
/// or a plain folder.
fn add_workspace(sandbox: &Sandbox, git_repo: bool) -> PathBuf {
    let folder = sandbox.folder("projeto");
    if git_repo {
        fs::write(folder.join("notes.txt"), "base\n").unwrap();
        git(&folder, &["init", "-q"]);
        git(&folder, &["add", "notes.txt"]);
        git(&folder, &["commit", "-q", "-m", "base"]);
    }
    let added = sandbox.cli(&["workspace", "add", folder.to_str().unwrap()]);
    assert_eq!(added["type"], "workspace_added", "{added}");
    folder
}

/// The first 8 characters of the stable ID of the workspace in `folder`.
fn short_workspace_id(folder: &Path) -> String {
    let manifest = fs::read_to_string(folder.join(".regents/workspace.toml")).unwrap();
    let id: toml::Value = toml::from_str(&manifest).unwrap();
    id["id"].as_str().unwrap()[..8].to_owned()
}

fn add_agent(folder: &Path, name: &str, isolation: &str) {
    fs::write(
        folder.join(format!(".regents/agents/{name}.md")),
        format!(
            "+++\nname = \"{name}\"\ncli = \"claude\"\nisolation = \"{isolation}\"\n+++\nVocê é {name}.\n"
        ),
    )
    .unwrap();
}

fn thread(sandbox: &Sandbox, id: &str) -> Value {
    sandbox.cli(&["thread", "get", id])["thread"].clone()
}

fn wait_for_state(sandbox: &Sandbox, id: &str, state: &str) -> Value {
    let mut last = Value::Null;
    let reached = wait_until(Duration::from_secs(10), || {
        last = thread(sandbox, id);
        last["state"] == state
    });
    assert!(reached, "{id} did not reach {state}: {last}");
    last
}

fn system_bodies(sandbox: &Sandbox, channel: &str) -> Vec<String> {
    sandbox.cli(&["channel", "read", channel])["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["author"]["kind"] == "system")
        .map(|message| message["body"].as_str().unwrap().to_owned())
        .collect()
}

// critério 24.1
#[test]
fn two_parallel_threads_of_a_worktree_agent_edit_the_same_file_without_overwriting() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, true);
    add_agent(&folder, "dev", "worktree");
    sandbox.cli(&["channel", "create", "deploy"]);

    sandbox.cli(&["channel", "post", "geral", "@dev", "um"]);
    sandbox.cli(&["channel", "post", "deploy", "@dev", "dois"]);

    let first = fake.wait_for_cwds("t1", 1)[0].clone();
    let second = fake.wait_for_cwds("t2", 1)[0].clone();
    assert_eq!(
        (
            &thread(&sandbox, "t1")["state"],
            &thread(&sandbox, "t2")["state"]
        ),
        (&"active".into(), &"active".into())
    );
    assert_ne!(first, second);
    assert_ne!(first, folder);
    assert_eq!(
        fs::read_to_string(first.join("notes.txt")).unwrap(),
        "linha de t1\n"
    );
    assert_eq!(
        fs::read_to_string(second.join("notes.txt")).unwrap(),
        "linha de t2\n"
    );
    assert_eq!(
        fs::read_to_string(folder.join("notes.txt")).unwrap(),
        "base\n"
    );
}

// critério 24.2
#[test]
fn the_worktree_stays_after_done_and_thread_get_shows_its_path() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, true);
    add_agent(&folder, "dev", "worktree");
    sandbox.cli(&["channel", "post", "geral", "@dev", "um"]);
    let cwd = fake.wait_for_cwds("t1", 1)[0].clone();

    fake.finish_turn("t1");

    let done = wait_for_state(&sandbox, "t1", "done");
    assert_eq!(done["isolation"], "worktree", "{done}");
    assert_eq!(done["worktree_path"], cwd.to_str().unwrap(), "{done}");
    assert_eq!(
        git(&cwd, &["branch", "--show-current"]).trim(),
        format!("regents/{}/dev-t1", short_workspace_id(&folder))
    );
    assert_eq!(
        fs::read_to_string(cwd.join("notes.txt")).unwrap(),
        "linha de t1\n"
    );
    assert!(
        git(&folder, &["worktree", "list", "--porcelain"])
            .contains(&format!("worktree {}\n", cwd.display())),
        "git does not list {}",
        cwd.display()
    );
}

// nota da #24 na #28: a thread de worktree recebe o caminho absoluto da wiki
#[test]
fn a_worktree_thread_prompt_points_at_the_absolute_wiki_of_the_workspace_folder() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, true);
    add_agent(&folder, "dev", "worktree");
    sandbox.cli(&["channel", "post", "geral", "@dev", "um"]);
    fake.wait_for_cwds("t1", 1);

    let args = fake.args("t1");

    let index = folder.join(".regents/wiki/index.md");
    let last = args
        .iter()
        .rposition(|line| line == "A wiki do workspace começa em .regents/wiki/index.md.")
        .unwrap_or_else(|| panic!("no wiki anchor in {args:?}"));
    assert!(
        args[last - 1].contains(index.to_str().unwrap()),
        "{:?}",
        &args[last - 1]
    );
    fake.finish_turn("t1");
}

// critério 24.3
#[test]
fn a_threaded_reply_resumes_the_thread_in_the_same_worktree() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, true);
    add_agent(&folder, "dev", "worktree");
    // The post from the worktree, a folder of no workspace, goes to the
    // workspace of the thread.
    fake.post_from("t1", "pronto");
    sandbox.cli(&["channel", "post", "geral", "@dev", "um"]);
    let posted = fake.wait_for_post("t1");
    assert_eq!(posted["message"]["author"]["id"], "dev", "{posted}");
    let session = {
        let args = fake.args("t1");
        let index = args.iter().position(|arg| arg == "--session-id").unwrap();
        args[index + 1].clone()
    };
    let project = sandbox.base.join("home/.claude/projects/-projeto");
    fs::create_dir_all(&project).unwrap();
    fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/regents/claude-2.1.332/one-turn.jsonl"
        ),
        project.join(format!("{session}.jsonl")),
    )
    .unwrap();
    fs::remove_file(fake.out.join("post-t1")).unwrap();
    fake.finish_turn("t1");
    wait_for_state(&sandbox, "t1", "done");
    let id = posted["message"]["id"].to_string();

    sandbox.cli(&["channel", "post", "--reply-to", &id, "geral", "continue"]);

    let cwds = fake.wait_for_cwds("t1", 2);
    assert_eq!(cwds[1], cwds[0]);
    assert_eq!(fake.args("t1")[..2], ["--resume", session.as_str()]);
    let resumed = thread(&sandbox, "t1");
    assert_eq!(resumed["turn"], 1, "{resumed}");
    assert_eq!(resumed["worktree_path"], cwds[0].to_str().unwrap());
}

// critério 24.4
#[test]
fn a_worktree_thread_in_a_folder_that_is_no_git_repository_does_not_start() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, false);
    add_agent(&folder, "dev", "worktree");

    sandbox.cli(&["channel", "post", "geral", "@dev", "um"]);

    let failed = wait_for_state(&sandbox, "t1", "failed");
    assert_eq!(failed.get("worktree_path"), None, "{failed}");
    assert_eq!(
        system_bodies(&sandbox, "geral"),
        ["a thread de @dev não iniciou: the agent runs in a git worktree, and the workspace folder is not a git repository"]
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(!fake.out.join("cwds-t1").exists(), "the CLI started");
}

// critério 24.5
#[test]
fn a_shared_agent_still_runs_in_the_workspace_folder() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, true);
    add_agent(&folder, "dev", "shared");

    sandbox.cli(&["channel", "post", "geral", "@dev", "um"]);

    assert_eq!(fake.wait_for_cwds("t1", 1), std::slice::from_ref(&folder));
    let active = thread(&sandbox, "t1");
    assert_eq!(active["isolation"], "shared", "{active}");
    assert_eq!(active.get("worktree_path"), None, "{active}");
    assert_eq!(
        fs::read_to_string(folder.join("notes.txt")).unwrap(),
        "linha de t1\n"
    );
    assert_eq!(
        git(&folder, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

// critério 24.3 (fallback de workspace): with two workspaces, the commands of
// a thread in its worktree, a folder of no workspace, go to the workspace of
// the thread and not to the active one.
#[test]
fn the_commands_of_a_worktree_thread_go_to_its_workspace_and_not_the_active_one() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, true);
    add_agent(&folder, "dev", "worktree");
    // The other workspace is the active one.
    let other = sandbox.folder("outro");
    let added = sandbox.cli(&["workspace", "add", other.to_str().unwrap(), "--focus"]);
    assert_eq!(added["type"], "workspace_added", "{added}");
    fake.post_from("t1", "pronto");

    sandbox.cli_in(&folder, &["channel", "post", "geral", "@dev", "um"]);

    let posted = fake.wait_for_post("t1");
    assert_eq!(posted["message"]["author"]["id"], "dev", "{posted}");
    let bodies: Vec<_> = fake.read_result("t1")["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["body"].as_str().unwrap().to_owned())
        .collect();
    assert!(bodies.contains(&"@dev um".to_owned()), "{bodies:?}");
    let geral = sandbox.cli_in(&folder, &["channel", "read", "geral"])["messages"].clone();
    assert!(
        geral
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["body"] == "pronto"),
        "{geral}"
    );
}

// critério 24.1 (branch nova): the branch of a worktree thread is always new.
// An existing branch of the same name, such as one left by a removed
// worktree, makes the thread fail and is not checked out.
#[test]
fn a_worktree_thread_does_not_reuse_an_existing_branch() {
    let sandbox = Sandbox::new();
    let fake = FakeClaude::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, true);
    add_agent(&folder, "dev", "worktree");
    let branch = format!("regents/{}/dev-t1", short_workspace_id(&folder));
    git(&folder, &["branch", &branch]);

    sandbox.cli(&["channel", "post", "geral", "@dev", "um"]);

    wait_for_state(&sandbox, "t1", "failed");
    let bodies = system_bodies(&sandbox, "geral");
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(
        bodies[0].starts_with("a thread de @dev não iniciou: cannot create its git worktree: ")
            && bodies[0].contains("already exists"),
        "{bodies:?}"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(!fake.out.join("cwds-t1").exists(), "the CLI started");
    assert_eq!(
        git(&folder, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}
