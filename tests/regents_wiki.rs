//! Wiki sources (ticket #28): `regents wiki add` copies a file into
//! `.regents/wiki/raw/` or records a URL there as a pending source. The wiki
//! lint (#29) runs on `regents wiki lint` and at the end of a thread of the
//! Chief of Staff that changed the wiki.

#![cfg(unix)]

mod regents_support;
pub mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use regents_support::{wait_until, Sandbox, REGENTS_BIN};
use serde_json::Value;

fn add_workspace(sandbox: &Sandbox, name: &str) -> PathBuf {
    let folder = sandbox.folder(name);
    let added = sandbox.cli(&["workspace", "add", folder.to_str().unwrap()]);
    assert_eq!(added["type"], "workspace_added", "{added}");
    folder
}

// critério 28.1
#[test]
fn wiki_add_copies_a_file_into_raw_and_a_second_file_with_the_same_name_keeps_the_first() {
    let sandbox = Sandbox::new();
    let _server = sandbox.start_server();
    let folder = add_workspace(&sandbox, "projeto");
    let first = sandbox.folder("downloads");
    let second = sandbox.folder("outra");
    fs::write(first.join("notas.pdf"), b"primeiro").unwrap();
    fs::write(second.join("notas.pdf"), b"segundo").unwrap();

    // A relative path names a file in the working directory of the command.
    let added = sandbox.cli_in(&first, &["wiki", "add", "notas.pdf"]);
    let again = sandbox.cli_in(
        &folder,
        &["wiki", "add", second.join("notas.pdf").to_str().unwrap()],
    );

    assert_eq!(added["type"], "wiki_source_added", "{added}");
    assert_eq!(added["path"], "raw/notas.pdf", "{added}");
    assert_eq!(again["path"], "raw/notas-2.pdf", "{again}");
    let raw = folder.join(".regents/wiki/raw");
    assert_eq!(fs::read(raw.join("notas.pdf")).unwrap(), b"primeiro");
    assert_eq!(fs::read(raw.join("notas-2.pdf")).unwrap(), b"segundo");
    assert_eq!(fs::read(first.join("notas.pdf")).unwrap(), b"primeiro");
}

// critério 28.2
#[test]
fn wiki_add_of_a_url_records_a_pending_source() {
    let sandbox = Sandbox::new();
    let _server = sandbox.start_server();
    let folder = add_workspace(&sandbox, "projeto");

    let added = sandbox.cli_in(
        &folder,
        &["wiki", "add", "https://example.com/guia/deploy?v=2"],
    );

    assert_eq!(added["type"], "wiki_source_added", "{added}");
    assert_eq!(added["url"], "https://example.com/guia/deploy?v=2");
    assert_eq!(added["path"], "raw/example.com-guia-deploy-v-2.url");
    assert_eq!(
        fs::read_to_string(folder.join(".regents/wiki/raw/example.com-guia-deploy-v-2.url"))
            .unwrap(),
        "https://example.com/guia/deploy?v=2\n"
    );
    // The schema tells the Chief of Staff what that record is.
    let schema = fs::read_to_string(folder.join(".regents/wiki/SCHEMA.md")).unwrap();
    assert!(schema.contains("`raw/<nome>.url`"), "{schema}");
}

#[test]
fn wiki_add_of_a_missing_file_writes_nothing() {
    let sandbox = Sandbox::new();
    let _server = sandbox.start_server();
    let folder = add_workspace(&sandbox, "projeto");

    let refused = sandbox.cli_error(&["wiki", "add", "/nao/existe.pdf"]);

    assert_eq!(refused["code"], "invalid_wiki_source", "{refused}");
    assert_eq!(
        fs::read_dir(folder.join(".regents/wiki/raw"))
            .unwrap()
            .count(),
        0
    );
}

/// A fake `claude` CLI: it reports `working`, runs the shell script
/// `edit-<thread id>` (or `edit-all`) of its output folder in the workspace
/// folder when it exists, and exits, so its thread ends done.
struct FakeChief {
    bin: PathBuf,
    out: PathBuf,
}

impl FakeChief {
    fn install(sandbox: &Sandbox) -> Self {
        let bin = sandbox.base.join("bin");
        let out = sandbox.base.join("fake");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&out).unwrap();
        let script = format!(
            r#"#!/bin/sh
out='{out}'
'{regents}' pane report-agent "$HERDR_PANE_ID" --source custom:fake-claude --agent claude --state working > /dev/null
for edit in "$out/edit-$REGENTS_THREAD_ID" "$out/edit-all"; do
  [ -f "$edit" ] && sh "$edit"
done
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

    /// The thread `thread` (or `all` threads) runs `script` in the workspace folder.
    fn edit(&self, thread: &str, script: &str) {
        fs::write(self.out.join(format!("edit-{thread}")), script).unwrap();
    }
}

fn messages(sandbox: &Sandbox) -> Vec<Value> {
    let read = sandbox.cli(&["channel", "read", "geral"]);
    read["messages"].as_array().unwrap().clone()
}

fn lint_reports(sandbox: &Sandbox) -> Vec<Value> {
    messages(sandbox)
        .into_iter()
        .filter(|m| m["author"]["kind"] == "system" && m["body"].as_str().unwrap().contains("lint"))
        .collect()
}

fn threads(sandbox: &Sandbox) -> Vec<Value> {
    sandbox.cli(&["thread", "list"])["threads"]
        .as_array()
        .unwrap()
        .clone()
}

/// Waits until `count` threads exist and none of them is queued or active.
fn wait_for_ended_threads(sandbox: &Sandbox, count: usize) -> Vec<Value> {
    let mut last = Vec::new();
    let ended = wait_until(Duration::from_secs(20), || {
        last = threads(sandbox);
        last.len() == count
            && last
                .iter()
                .all(|thread| thread["state"] != "active" && thread["state"] != "queued")
    });
    assert!(ended, "the threads did not end: {last:?}");
    last
}

/// A wiki with one problem of each kind, as the lint orders them.
fn write_synthetic_wiki(folder: &Path) {
    let wiki = folder.join(".regents/wiki");
    fs::write(
        wiki.join("index.md"),
        "# Índice\n\n- [A](a.md): a\n- [B](b.md): b\n",
    )
    .unwrap();
    fs::write(wiki.join("a.md"), "# A\n\n[C](c.md) [falta](falta.md)\n").unwrap();
    fs::write(wiki.join("b.md"), "# B\n").unwrap();
    fs::write(wiki.join("c.md"), "# C\n\n[A](a.md)\n").unwrap();
    fs::write(wiki.join("raw/guia.url"), "https://example.com\n").unwrap();
}

// critério 29.1
#[test]
fn wiki_lint_shows_the_four_problems_of_a_synthetic_tree() {
    let sandbox = Sandbox::new();
    let fake = FakeChief::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, "projeto");
    write_synthetic_wiki(&folder);

    let linted = sandbox.cli_in(&folder, &["wiki", "lint"]);

    assert_eq!(linted["type"], "wiki_linted", "{linted}");
    assert_eq!(
        linted["problems"],
        serde_json::json!([
            {"kind": "broken_link", "path": "a.md", "target": "falta.md"},
            {"kind": "orphan_page", "path": "b.md"},
            {"kind": "page_not_in_index", "path": "c.md"},
            {"kind": "pending_source", "path": "raw/guia.url"},
        ])
    );
    let reports = lint_reports(&sandbox);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0]["id"], linted["message_id"]);
    for name in ["falta.md", "b.md", "c.md", "raw/guia.url"] {
        assert!(
            reports[0]["body"].as_str().unwrap().contains(name),
            "{reports:?}"
        );
    }
}

// critério 29.2
#[test]
fn wiki_lint_of_a_sound_wiki_posts_nothing() {
    let sandbox = Sandbox::new();
    let _server = sandbox.start_server();
    let folder = add_workspace(&sandbox, "projeto");
    let wiki = folder.join(".regents/wiki");
    fs::write(
        wiki.join("index.md"),
        "# Índice\n\n- [Deploy](deploy.md): passos\n",
    )
    .unwrap();
    fs::write(wiki.join("deploy.md"), "# Deploy\n\n[guia](raw/guia.url)\n").unwrap();
    fs::write(wiki.join("raw/guia.url"), "https://example.com\n").unwrap();
    fs::write(
        wiki.join("log.md"),
        "# Log\n\n## 2026-11-29 ingestão raw/guia.url\n",
    )
    .unwrap();

    let linted = sandbox.cli_in(&folder, &["wiki", "lint"]);

    assert_eq!(linted["type"], "wiki_linted", "{linted}");
    assert_eq!(linted["problems"], serde_json::json!([]));
    assert!(linted.get("message_id").is_none(), "{linted}");
    assert_eq!(messages(&sandbox), Vec::<Value>::new());
    assert_eq!(threads(&sandbox), Vec::<Value>::new());
}

// critérios 29.3 e 29.4
#[test]
fn a_chief_thread_that_changed_the_wiki_lints_it_and_the_report_opens_a_chief_thread() {
    let sandbox = Sandbox::new();
    let fake = FakeChief::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let _folder = add_workspace(&sandbox, "projeto");
    // t1 writes a page outside the index; t2, the thread of the report,
    // changes nothing.
    fake.edit("t1", "printf '# Nova\\n' > .regents/wiki/nova.md\n");

    sandbox.cli(&[
        "channel", "post", "geral", "@chief", "escreva", "a", "página",
    ]);
    let ended = wait_for_ended_threads(&sandbox, 2);

    // critério 29.4: a system message of t1 mentions the Chief of Staff and
    // opens its thread t2, one level deeper in the chain of t1.
    let reports = lint_reports(&sandbox);
    assert_eq!(reports.len(), 1, "{reports:?}");
    let report = &reports[0];
    assert_eq!(report["origin_thread_id"], "t1", "{report}");
    assert_eq!(report["mentions"], serde_json::json!(["chief"]), "{report}");
    assert!(
        report["body"].as_str().unwrap().starts_with("@chief "),
        "{report}"
    );
    assert!(
        report["body"].as_str().unwrap().contains("nova.md"),
        "{report}"
    );
    let t2 = ended.iter().find(|thread| thread["id"] == "t2").unwrap();
    assert_eq!(t2["agent"], "chief", "{t2}");
    assert_eq!(t2["origin_message_id"], report["id"], "{t2}");
    // critério 29.3: t2 did not change the wiki, so no second report, although
    // the wiki still has the problem.
    assert!(!wait_until(Duration::from_millis(500), || lint_reports(
        &sandbox
    )
    .len()
        > 1));
    assert_eq!(threads(&sandbox).len(), 2);
}

// The guard against a loop: every report thread changes the wiki and leaves
// a problem, and the chain of reports stops at `max_delegation_depth` (3).
#[test]
fn a_chain_of_lint_reports_stops_at_the_delegation_depth() {
    let sandbox = Sandbox::new();
    let fake = FakeChief::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let _folder = add_workspace(&sandbox, "projeto");
    fake.edit(
        "all",
        "printf '# Nova\\n' > \".regents/wiki/nova-$REGENTS_THREAD_ID.md\"\n",
    );

    sandbox.cli(&["channel", "post", "geral", "@chief", "escreva"]);
    wait_for_ended_threads(&sandbox, 3);

    let refused = wait_until(Duration::from_secs(10), || {
        messages(&sandbox).iter().any(|m| {
            m["author"]["kind"] == "system"
                && m["body"].as_str().unwrap().contains("max_delegation_depth")
        })
    });
    assert!(refused, "{:?}", messages(&sandbox));
    assert_eq!(lint_reports(&sandbox).len(), 3);
    assert_eq!(threads(&sandbox).len(), 3);
}

// critério 29.3: two threads of the Chief of Staff run at the same time and
// only one changes the wiki. The change gives one report, not one per thread.
#[test]
fn two_running_chief_threads_and_one_wiki_change_give_one_report() {
    let sandbox = Sandbox::new();
    let fake = FakeChief::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let _folder = add_workspace(&sandbox, "projeto");
    sandbox.cli(&["channel", "create", "dev"]);
    // t1 changes nothing and runs until t2 wrote its page.
    fake.edit(
        "t1",
        "i=0; while [ ! -f .regents/t2-wrote ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done\n",
    );
    fake.edit(
        "t2",
        "printf '# Nova\\n' > .regents/wiki/nova.md; touch .regents/t2-wrote\n",
    );

    sandbox.cli(&["channel", "post", "geral", "@chief", "leia"]);
    assert!(wait_until(Duration::from_secs(10), || threads(&sandbox)
        .len()
        == 1));
    sandbox.cli(&["channel", "post", "dev", "@chief", "escreva"]);
    // t1, t2 and t3, the thread of the one report.
    wait_for_ended_threads(&sandbox, 3);

    assert!(!wait_until(Duration::from_millis(500), || threads(
        &sandbox
    )
    .len()
        > 3));
    let mut reports = lint_reports(&sandbox);
    let dev = sandbox.cli(&["channel", "read", "dev"]);
    reports.extend(
        dev["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| {
                m["author"]["kind"] == "system" && m["body"].as_str().unwrap().contains("lint")
            })
            .cloned(),
    );
    assert_eq!(reports.len(), 1, "{reports:?}");
}

// critério 29.4: the Chief of Staff that runs `wiki lint` in its thread gets
// the problems, and no report opens another thread of it.
#[test]
fn wiki_lint_from_a_chief_thread_returns_the_problems_and_posts_nothing() {
    let sandbox = Sandbox::new();
    let fake = FakeChief::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, "projeto");
    write_synthetic_wiki(&folder);
    let out = sandbox.base.join("lint-out.json");
    fake.edit(
        "t1",
        &format!("'{REGENTS_BIN}' wiki lint > '{}'\n", out.display()),
    );

    sandbox.cli(&["channel", "post", "geral", "@chief", "confira", "a", "wiki"]);
    wait_for_ended_threads(&sandbox, 1);

    let raw: Value = serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
    let linted = &raw["result"];
    assert_eq!(linted["type"], "wiki_linted", "{linted}");
    assert_eq!(linted["problems"].as_array().unwrap().len(), 4, "{linted}");
    assert!(linted.get("message_id").is_none(), "{linted}");
    assert!(!wait_until(Duration::from_millis(500), || threads(
        &sandbox
    )
    .len()
        > 1));
    assert_eq!(lint_reports(&sandbox), Vec::<Value>::new());
}

// A direct conversation with the Chief of Staff stays open until its pane
// closes, so a channel thread that changed the wiki must lint right away
// instead of deferring to the direct conversation, and closing the direct
// conversation afterwards must not repeat the report.
#[test]
fn a_direct_chief_conversation_does_not_delay_or_duplicate_wiki_lint() {
    let sandbox = Sandbox::new();
    let fake = FakeChief::install(&sandbox);
    let _server = sandbox.start_server_with_env(&[fake.path_env()]);
    let folder = add_workspace(&sandbox, "projeto");
    // t1 is the direct conversation: it stays open until its pane closes.
    fake.edit("t1", "sleep 60\n");
    // t2 is the channel thread that changes the wiki.
    fake.edit("t2", "printf '# Nova\\n' > .regents/wiki/nova.md\n");

    let opened = sandbox.cli_in(&folder, &["agent", "open", "chief"]);
    assert_eq!(opened["type"], "thread_info", "{opened}");
    let direct = &opened["thread"];
    assert_eq!(direct["id"], "t1", "{direct}");
    let direct_pane = direct["pane_id"].as_str().unwrap();

    sandbox.cli(&[
        "channel", "post", "geral", "@chief", "escreva", "a", "página",
    ]);

    // While t1 is still open, t2 ends, lints the wiki, and opens t3.
    let linted_while_direct_open = wait_until(Duration::from_secs(20), || {
        let all = threads(&sandbox);
        all.len() == 3
            && all
                .iter()
                .any(|t| t["id"] == "t1" && t["state"] == "active")
            && all.iter().any(|t| t["id"] == "t2" && t["state"] == "done")
            && all.iter().any(|t| t["id"] == "t3" && t["state"] == "done")
    });
    assert!(
        linted_while_direct_open,
        "lint did not run while direct conversation was open: {:?}",
        threads(&sandbox)
    );
    let reports = lint_reports(&sandbox);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0]["origin_thread_id"], "t2", "{reports:?}");

    // Closing the direct conversation afterwards must not post a second report.
    sandbox.api("pane.close", serde_json::json!({"pane_id": direct_pane}));
    wait_for_ended_threads(&sandbox, 3);
    assert!(!wait_until(Duration::from_millis(500), || lint_reports(
        &sandbox
    )
    .len()
        > 1));
    assert_eq!(threads(&sandbox).len(), 3);
}
