//! `regents thread` and `regents agent list/create/remove/add-from-library/open` and
//! `regents agent library list` (Regents, ADR-0004). `thread
//! output` is no API command: it shows the recorded output of an ended
//! thread, and the popup of an ended thread runs it. In the
//! regents binary, `agent list/create/remove` manage the agent definitions of the workspace;
//! the other `agent` commands stay herdr's commands for agent processes.

use std::path::Path;

use clap::Command;

use crate::api::schema::threads::{
    AgentDefinitionAddFromLibraryProjection, AgentDefinitionCreateProjection,
    AgentDefinitionListProjection, AgentDefinitionRemoveProjection, ThreadDecisionProjection,
    ThreadDirectOpenProjection, ThreadListProjection, ThreadOpenProjection,
};
use crate::api::schema::{Method, Request};

use super::projection::{self, Input, Leaf, ParseError};

/// `thread output`: the command that the popup of an ended thread runs.
pub(crate) const OUTPUT_COMMAND: &str = "output";

const THREAD_LEAVES: [Leaf; 7] = [
    Leaf {
        name: "list",
        about: "List the threads of the workspace",
        id: "cli:thread:list",
        arguments: ThreadListProjection::arguments,
        method: |matches| ThreadListProjection::from_matches(matches).map(Method::ThreadList),
    },
    Leaf {
        name: "get",
        about: "Show a thread and its delegation chain",
        id: "cli:thread:get",
        arguments: ThreadOpenProjection::arguments,
        method: |matches| ThreadOpenProjection::from_matches(matches).map(Method::ThreadGet),
    },
    Leaf {
        name: "open",
        about: "Open a thread as a popup over the layout",
        id: "cli:thread:open",
        arguments: ThreadOpenProjection::arguments,
        method: |matches| ThreadOpenProjection::from_matches(matches).map(Method::ThreadOpen),
    },
    Leaf {
        name: "pin",
        about: "Move a running thread, with its process, into the layout as a pane",
        id: "cli:thread:pin",
        arguments: ThreadOpenProjection::arguments,
        method: |matches| ThreadOpenProjection::from_matches(matches).map(Method::ThreadPin),
    },
    Leaf {
        name: "resume",
        about: "Resume an interrupted thread with its saved CLI session",
        id: "cli:thread:resume",
        arguments: ThreadOpenProjection::arguments,
        method: |matches| ThreadOpenProjection::from_matches(matches).map(Method::ThreadResume),
    },
    Leaf {
        name: "accept",
        about: "Take the mention that waits for this thread (run it from the thread)",
        id: "cli:thread:accept",
        arguments: ThreadDecisionProjection::arguments,
        method: |matches| ThreadDecisionProjection::from_matches(matches).map(Method::ThreadAccept),
    },
    Leaf {
        name: "fork",
        about:
            "Leave the mention that waits for this thread to a new thread (run it from the thread)",
        id: "cli:thread:fork",
        arguments: ThreadDecisionProjection::arguments,
        method: |matches| ThreadDecisionProjection::from_matches(matches).map(Method::ThreadFork),
    },
];

pub(crate) fn thread_id() -> Input<String> {
    Input::positional("thread_id", 0, |slot, value| {
        *slot = value.to_owned();
        Ok(())
    })
    .value_name("THREAD_ID")
}

fn output_command() -> Command {
    Command::new(OUTPUT_COMMAND)
        .about("Show the recorded output of an ended thread of the workspace folder")
        .arg(
            clap::Arg::new("thread_id")
                .value_name("THREAD_ID")
                .required(true),
        )
}

/// `thread output <id>`: prints the output that the server recorded when the
/// thread ended. On a terminal it then waits for `q`, Esc or Ctrl-C and
/// ignores every other key, so the popup stays read only.
pub(crate) fn run_output(args: &[String]) -> std::io::Result<i32> {
    let matches = match output_command()
        .bin_name(format!(
            "{} thread {OUTPUT_COMMAND}",
            crate::build_info::product_name()
        ))
        .no_binary_name(true)
        .try_get_matches_from(args)
    {
        Ok(matches) => matches,
        Err(error) => return super::print_clap_error(&error),
    };
    let thread_id = matches
        .get_one::<String>("thread_id")
        .cloned()
        .unwrap_or_default();
    let cwd = std::env::current_dir()?;
    let Some(text) = crate::regents::threads::read_output_from(&cwd, &thread_id) else {
        eprintln!("no recorded output for thread {thread_id}");
        return Ok(1);
    };
    show_output(&text)?;
    Ok(0)
}

fn show_output(text: &str) -> std::io::Result<()> {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
    use std::io::{IsTerminal, Write};

    let mut stdout = std::io::stdout();
    if !stdout.is_terminal() {
        return stdout.write_all(text.as_bytes());
    }
    crossterm::terminal::enable_raw_mode()?;
    // Raw mode does not turn a line feed into a new line.
    let shown = text.replace('\n', "\r\n");
    let result = write!(stdout, "{shown}\x1b[0m\r\n[q: close]")
        .and_then(|()| stdout.flush())
        .and_then(|()| loop {
            if let Event::Key(key) = crossterm::event::read()? {
                let quit = key.kind != KeyEventKind::Release
                    && (matches!(key.code, KeyCode::Char('q') | KeyCode::Esc)
                        || (key.code == KeyCode::Char('c')
                            && key.modifiers.contains(KeyModifiers::CONTROL)));
                if quit {
                    break Ok(());
                }
            }
        });
    let _ = crossterm::terminal::disable_raw_mode();
    result
}

pub(crate) fn agent_name() -> Input<String> {
    Input::positional("name", 0, |slot, value| {
        *slot = value.to_owned();
        Ok(())
    })
    .value_name("NAME")
}

pub(crate) fn agent_cli() -> Input<String> {
    Input::value("cli", "CLI", |slot, value| {
        *slot = value.to_owned();
        Ok(())
    })
    .required()
    .help("Agent CLI: claude, codex or agy")
}

const AGENT_LEAVES: [Leaf; 5] = [
    Leaf {
        name: "list",
        about: "List the agents of the workspace",
        id: "cli:agent:list",
        arguments: AgentDefinitionListProjection::arguments,
        method: |matches| {
            AgentDefinitionListProjection::from_matches(matches).map(Method::AgentDefinitionList)
        },
    },
    Leaf {
        name: "create",
        about: "Create an agent of the workspace (you or the Chief of Staff only)",
        id: "cli:agent:create",
        arguments: AgentDefinitionCreateProjection::arguments,
        method: |matches| {
            AgentDefinitionCreateProjection::from_matches(matches)
                .map(Method::AgentDefinitionCreate)
        },
    },
    Leaf {
        name: "remove",
        about: "Remove an agent of the workspace; the Chief of Staff stays",
        id: "cli:agent:remove",
        arguments: AgentDefinitionRemoveProjection::arguments,
        method: |matches| {
            AgentDefinitionRemoveProjection::from_matches(matches)
                .map(Method::AgentDefinitionRemove)
        },
    },
    Leaf {
        name: "add-from-library",
        about:
            "Copy an agent of the agent library into the workspace (you or the Chief of Staff only)",
        id: "cli:agent:add-from-library",
        arguments: AgentDefinitionAddFromLibraryProjection::arguments,
        method: |matches| {
            AgentDefinitionAddFromLibraryProjection::from_matches(matches)
                .map(Method::AgentDefinitionAddFromLibrary)
        },
    },
    Leaf {
        name: "open",
        about: "Open a direct conversation with an agent in a visible pane",
        id: "cli:agent:open",
        arguments: ThreadDirectOpenProjection::arguments,
        method: |matches| {
            ThreadDirectOpenProjection::from_matches(matches).map(Method::ThreadDirectOpen)
        },
    },
];

const LIBRARY_COMMAND: &str = "library";

const LIBRARY_LEAVES: [Leaf; 1] = [Leaf {
    name: "list",
    about: "List the agents of the agent library",
    id: "cli:agent:library:list",
    arguments: super::workspace_bindings::WorkspaceListProjection::arguments,
    method: |matches| {
        super::workspace_bindings::WorkspaceListProjection::from_matches(matches)
            .map(Method::AgentDefinitionLibraryList)
    },
}];

pub(crate) fn command() -> Command {
    Command::new("thread")
        .about("Show the threads of the workspace and decide about a pending mention over the socket API")
        .subcommand_required(true)
        .subcommands(THREAD_LEAVES.iter().map(Leaf::command))
        .subcommand(output_command())
}

fn agent_command() -> Command {
    Command::new("agent").subcommands(AGENT_LEAVES.iter().map(Leaf::command))
}

/// True for the `agent` commands that Regents replaces.
pub(crate) fn is_regents_agent_command(args: &[String]) -> bool {
    matches!(
        args.first().map(String::as_str),
        Some("list" | "create" | "remove" | "add-from-library" | "open" | LIBRARY_COMMAND)
    )
}

pub(crate) fn thread_request(args: &[String]) -> Result<Request, ParseError> {
    let cwd = std::env::current_dir().map_err(ParseError::Io)?;
    let mut request = with_folder_workspace(
        projection::group_request(command(), &THREAD_LEAVES, args)?,
        &cwd,
    )?;
    if let Method::ThreadAccept(params) | Method::ThreadFork(params) = &mut request.method {
        params.thread_id = super::channel_bindings::env_value(crate::regents::THREAD_ID_ENV_VAR);
        params.thread_token =
            super::channel_bindings::env_value(crate::regents::THREAD_TOKEN_ENV_VAR);
    }
    Ok(request)
}

pub(crate) fn agent_request(args: &[String]) -> Result<Request, ParseError> {
    if args.first().map(String::as_str) == Some(LIBRARY_COMMAND) {
        // The group name is the whole command path, for the usage and errors.
        let library = Command::new(format!("agent {LIBRARY_COMMAND}"))
            .subcommands(LIBRARY_LEAVES.iter().map(Leaf::command));
        return projection::group_request(library, &LIBRARY_LEAVES, &args[1..]);
    }
    let cwd = std::env::current_dir().map_err(ParseError::Io)?;
    let mut request = with_folder_workspace(
        projection::group_request(agent_command(), &AGENT_LEAVES, args)?,
        &cwd,
    )?;
    let (thread_id, thread_token) = match &mut request.method {
        Method::AgentDefinitionCreate(params) => (&mut params.thread_id, &mut params.thread_token),
        Method::AgentDefinitionRemove(params) => (&mut params.thread_id, &mut params.thread_token),
        Method::AgentDefinitionAddFromLibrary(params) => {
            (&mut params.thread_id, &mut params.thread_token)
        }
        _ => return Ok(request),
    };
    *thread_id = super::channel_bindings::env_value(crate::regents::THREAD_ID_ENV_VAR);
    *thread_token = super::channel_bindings::env_value(crate::regents::THREAD_TOKEN_ENV_VAR);
    Ok(request)
}

/// Without `--workspace`, the workspace is the folder that holds `cwd`, as
/// for `channel` commands.
fn with_folder_workspace(mut request: Request, cwd: &Path) -> Result<Request, ParseError> {
    let workspace_id = match &mut request.method {
        Method::ThreadList(params) => &mut params.workspace_id,
        Method::ThreadOpen(params)
        | Method::ThreadGet(params)
        | Method::ThreadResume(params)
        | Method::ThreadPin(params) => &mut params.workspace_id,
        Method::ThreadAccept(params) | Method::ThreadFork(params) => &mut params.workspace_id,
        Method::AgentDefinitionList(params) => &mut params.workspace_id,
        Method::AgentDefinitionCreate(params) => &mut params.workspace_id,
        Method::AgentDefinitionRemove(params) => &mut params.workspace_id,
        Method::AgentDefinitionAddFromLibrary(params) => &mut params.workspace_id,
        Method::ThreadDirectOpen(params) => &mut params.workspace_id,
        _ => return Ok(request),
    };
    if workspace_id.is_none() {
        *workspace_id = super::channel_bindings::cwd_workspace_id(cwd);
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn thread_list_and_agent_list_build_their_requests() {
        let outside = std::env::temp_dir();
        let thread = with_folder_workspace(
            projection::group_request(command(), &THREAD_LEAVES, &owned(&["list"])).unwrap(),
            &outside,
        )
        .unwrap();
        let agent = with_folder_workspace(
            projection::group_request(
                agent_command(),
                &AGENT_LEAVES,
                &owned(&["list", "--workspace", "w1"]),
            )
            .unwrap(),
            &outside,
        )
        .unwrap();

        assert_eq!(
            serde_json::to_value(thread).unwrap()["method"],
            "thread.list"
        );
        let agent = serde_json::to_value(agent).unwrap();
        assert_eq!(agent["method"], "agent.definition.list");
        assert_eq!(agent["params"]["workspace_id"], "w1");
        assert!(is_regents_agent_command(&owned(&["list"])));
        assert!(!is_regents_agent_command(&owned(&["start", "x"])));
    }
}
