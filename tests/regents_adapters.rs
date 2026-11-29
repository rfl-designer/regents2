//! The codex and agy adapters (ticket #22): a mention of a codex agent and
//! of an agy agent opens a thread of each CLI in the same flow as claude.
//! The tests put fake `codex` and `agy` CLIs on the server `PATH`. Each fake
//! reports its own session ID as the herdr integration of the CLI does,
//! records its arguments, posts its reply and exits after its work, which
//! ends the thread done: once the official integration owns the pane
//! session, herdr takes the idle state of codex and agy only from the
//! screen, which the fakes do not draw.

#![cfg(unix)]

mod regents_support;
pub mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use regents_support::{wait_until, Sandbox, REGENTS_BIN};
use serde_json::Value;

/// `(cli, herdr integration source, session ID the fake reports)`.
const FAKES: [(&str, &str, &str); 2] = [
    (
        "codex",
        "herdr:codex",
        "01a22331-ab19-7e12-bbee-e3b5a80f6ffe",
    ),
    (
        "agy",
        "herdr:antigravity_cli",
        "80b9a72f-0f0c-44ef-af6f-f3ce07287fdc",
    ),
];

struct FakeClis {
    bin: PathBuf,
    out: PathBuf,
}

impl FakeClis {
    /// Each fake writes its arguments (NUL separated) to `<cli>-args`,
    /// reports `working` and its session, posts `resposta de <cli>` to
    /// `#geral` and exits. The fake `claude` reports no session: Regents
    /// names it.
    fn install(sandbox: &Sandbox) -> Self {
        let bin = sandbox.base.join("bin");
        let out = sandbox.base.join("fake");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&out).unwrap();
        let session_reports = FAKES
            .map(|(cli, source, session)| {
                (
                    cli,
                    format!(
                        "'{REGENTS_BIN}' pane report-agent-session \"$HERDR_PANE_ID\" --source {source} --agent {cli} --seq 1 --agent-session-id {session} --session-start-source startup > /dev/null"
                    ),
                )
            })
            .into_iter()
            .chain([("claude", String::new())]);
        for (cli, session_report) in session_reports {
            let script = format!(
                r#"#!/bin/sh
out='{out}'
for arg in "$@"; do printf '%s\0' "$arg"; done > "$out/{cli}-args.tmp"
mv "$out/{cli}-args.tmp" "$out/{cli}-args"
'{regents}' pane report-agent "$HERDR_PANE_ID" --source custom:fake-{cli} --agent {cli} --state working > /dev/null
{session_report}
'{regents}' channel post geral "resposta de {cli}" > /dev/null
"#,
                out = out.display(),
                regents = REGENTS_BIN,
            );
            let path = bin.join(cli);
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self { bin, out }
    }

    fn env(&self, sandbox: &Sandbox) -> Vec<(&'static str, String)> {
        let inherited = std::env::var("PATH").unwrap_or_default();
        vec![
            ("PATH", format!("{}:{inherited}", self.bin.display())),
            (
                "CODEX_HOME",
                sandbox.base.join("home/.codex").display().to_string(),
            ),
        ]
    }

    /// The arguments of the last launch of `cli`, after it started; the file
    /// goes away, so the next call waits for the next launch.
    fn take_args(&self, cli: &str) -> Vec<String> {
        let file = self.out.join(format!("{cli}-args"));
        assert!(
            wait_until(Duration::from_secs(10), || file.is_file()),
            "the fake {cli} did not start"
        );
        let args = String::from_utf8(fs::read(&file).unwrap())
            .unwrap()
            .split_terminator('\0')
            .map(str::to_owned)
            .collect();
        fs::remove_file(file).unwrap();
        args
    }
}

fn threads(sandbox: &Sandbox) -> Vec<Value> {
    sandbox.cli(&["thread", "list"])["threads"]
        .as_array()
        .unwrap()
        .clone()
}

fn messages(sandbox: &Sandbox) -> Vec<Value> {
    sandbox.cli(&["channel", "read", "geral"])["messages"]
        .as_array()
        .unwrap()
        .clone()
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> &'a str {
    let index = args
        .iter()
        .position(|arg| arg == flag)
        .unwrap_or_else(|| panic!("no {flag} in {args:?}"));
    &args[index + 1]
}

/// A workspace with the codex agent `rev` and the agy agent `gem`, and a
/// human message that mentions both; `(folder, threads when both are done)`.
fn both_threads_done(sandbox: &Sandbox) -> (PathBuf, Vec<Value>) {
    let folder = sandbox.folder("projeto");
    let added = sandbox.cli(&["workspace", "add", folder.to_str().unwrap()]);
    assert_eq!(added["type"], "workspace_added", "{added}");
    let agents = folder.join(".regents/agents");
    fs::write(
        agents.join("rev.md"),
        "+++\nname = \"rev\"\ncli = \"codex\"\nmodel = \"gpt-5.5\"\n+++\nVocê revisa \"código\".\n",
    )
    .unwrap();
    fs::write(
        agents.join("gem.md"),
        "+++\nname = \"gem\"\ncli = \"agy\"\nmodel = \"gemini-3-pro\"\n+++\nVocê pesquisa.\n",
    )
    .unwrap();

    sandbox.cli(&["channel", "post", "geral", "@rev", "e", "@gem", "olhem"]);

    let mut listed = Vec::new();
    let done = wait_until(Duration::from_secs(15), || {
        listed = threads(sandbox);
        listed.len() == 2 && listed.iter().all(|thread| thread["state"] == "done")
    });
    assert!(done, "the threads did not end done: {listed:?}");
    (folder, listed)
}

// critério 22.1
#[test]
fn a_mention_of_a_codex_and_an_agy_agent_opens_their_threads_and_gets_the_replies() {
    let sandbox = Sandbox::new();
    let fakes = FakeClis::install(&sandbox);
    let _server = sandbox.start_server_with_env(&fakes.env(&sandbox));

    let (_, listed) = both_threads_done(&sandbox);

    for (agent, (_, _, session)) in ["rev", "gem"].into_iter().zip(FAKES) {
        let thread = listed
            .iter()
            .find(|thread| thread["agent"] == agent)
            .unwrap_or_else(|| panic!("no thread of @{agent}: {listed:?}"));
        assert_eq!(thread["channel"], "geral");
        // The session that the integration reported resumes the thread.
        assert_eq!(thread["session_id"], session, "{thread}");
    }
    let replies: Vec<(Value, Value)> = messages(&sandbox)
        .into_iter()
        .filter(|message| message["author"]["kind"] == "agent")
        .map(|message| (message["author"]["id"].clone(), message["body"].clone()))
        .collect();
    assert!(
        replies.contains(&("rev".into(), "resposta de codex".into())),
        "{replies:?}"
    );
    assert!(
        replies.contains(&("gem".into(), "resposta de agy".into())),
        "{replies:?}"
    );
}

// critério 22.2
#[test]
fn each_fake_cli_gets_the_role_and_the_model_and_a_reply_resumes_its_session() {
    let sandbox = Sandbox::new();
    let fakes = FakeClis::install(&sandbox);
    let _server = sandbox.start_server_with_env(&fakes.env(&sandbox));

    let (folder, _) = both_threads_done(&sandbox);

    let codex = fakes.take_args("codex");
    assert_eq!(
        flag_value(&codex, "-c"),
        // A TOML literal string: codex parses the value as TOML.
        r#"developer_instructions='Você revisa "código".'"#
    );
    assert_eq!(flag_value(&codex, "-m"), "gpt-5.5");
    assert!(codex.last().unwrap().contains("@rev e @gem"), "{codex:?}");
    let agy = fakes.take_args("agy");
    assert_eq!(flag_value(&agy, "--agent"), "regents-gem");
    assert_eq!(flag_value(&agy, "--model"), "gemini-3-pro");
    assert!(
        flag_value(&agy, "--prompt-interactive").contains("@rev e @gem"),
        "{agy:?}"
    );
    let custom_agent = fs::read_to_string(folder.join(".agents/agents/regents-gem.md")).unwrap();
    assert!(
        custom_agent.starts_with("---\nname: regents-gem\n"),
        "{custom_agent}"
    );
    assert!(
        custom_agent.ends_with("---\nVocê pesquisa.\n"),
        "{custom_agent}"
    );

    // A threaded reply resumes the reported codex session.
    let (_, _, session) = FAKES[0];
    let rollouts = sandbox.base.join("home/.codex/sessions/2026/11/28");
    fs::create_dir_all(&rollouts).unwrap();
    fs::write(
        rollouts.join(format!("rollout-2026-11-28T14-26-27-{session}.jsonl")),
        "",
    )
    .unwrap();
    let reply_to = messages(&sandbox)
        .into_iter()
        .find(|message| message["author"]["id"] == "rev")
        .unwrap()["id"]
        .to_string();
    sandbox.cli(&[
        "channel",
        "post",
        "--reply-to",
        &reply_to,
        "geral",
        "continue",
    ]);

    let resumed = fakes.take_args("codex");
    assert_eq!(resumed[0], "resume", "{resumed:?}");
    assert_eq!(resumed[resumed.len() - 2], session, "{resumed:?}");
    assert_eq!(flag_value(&resumed, "-m"), "gpt-5.5");
    assert!(resumed.last().unwrap().contains("continue"), "{resumed:?}");
}

/// The arguments that each fake CLI gets for a thread of an agent with
/// `approval` (`None`: no key in the file): one agent of each CLI, all
/// mentioned in one message.
fn launch_args_with_approval(approval: Option<&str>) -> Vec<(&'static str, Vec<String>)> {
    let sandbox = Sandbox::new();
    let fakes = FakeClis::install(&sandbox);
    let _server = sandbox.start_server_with_env(&fakes.env(&sandbox));
    let folder = sandbox.folder("projeto");
    let added = sandbox.cli(&["workspace", "add", folder.to_str().unwrap()]);
    assert_eq!(added["type"], "workspace_added", "{added}");
    let line = approval.map_or(String::new(), |value| format!("approval = \"{value}\"\n"));
    for (name, cli) in [("cla", "claude"), ("rev", "codex"), ("gem", "agy")] {
        fs::write(
            folder.join(format!(".regents/agents/{name}.md")),
            format!("+++\nname = \"{name}\"\ncli = \"{cli}\"\n{line}+++\nVocê é {name}.\n"),
        )
        .unwrap();
    }

    sandbox.cli(&["channel", "post", "geral", "@cla", "@rev", "@gem", "olhem"]);

    ["claude", "codex", "agy"]
        .into_iter()
        .map(|cli| (cli, fakes.take_args(cli)))
        .collect()
}

// critério 23.1
#[test]
fn with_auto_approval_each_fake_cli_gets_its_no_approval_flag() {
    let expected = [
        ("claude", "--dangerously-skip-permissions"),
        ("codex", "--dangerously-bypass-approvals-and-sandbox"),
        ("agy", "--dangerously-skip-permissions"),
    ];

    for ((cli, args), (_, flag)) in launch_args_with_approval(Some("auto"))
        .into_iter()
        .zip(expected)
    {
        assert!(
            args.iter().any(|arg| arg == flag),
            "{cli} without {flag}: {args:?}"
        );
    }
}

// critério 23.2
#[test]
fn with_default_approval_no_fake_cli_gets_an_extra_flag() {
    for approval in [Some("default"), None] {
        for (cli, args) in launch_args_with_approval(approval) {
            assert!(
                !args.iter().any(|arg| arg.contains("dangerously")
                    || arg.starts_with("--permission-mode")
                    || arg == "-a"
                    || arg.starts_with("--ask-for-approval")),
                "{cli} with {approval:?}: {args:?}"
            );
        }
    }
}
