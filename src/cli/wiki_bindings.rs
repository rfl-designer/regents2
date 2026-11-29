//! `regents wiki add` (Regents wiki, #28) and `regents wiki lint` (#29). The
//! CLI sends a file as an absolute path, so the server copies the file that
//! the caller named in its own working directory.

use std::path::Path;

use clap::Command;

use crate::api::schema::wiki::{WikiAddProjection, WikiLintProjection};
use crate::api::schema::{Method, Request};

use super::projection::{self, Input, Leaf, ParseError};

/// The source of `wiki add`: a file path or an `http`/`https` URL.
pub(crate) fn source() -> Input<String> {
    Input::positional("source", 0, |slot, value| {
        *slot = value.to_owned();
        Ok(())
    })
    .value_name("FILE_OR_URL")
}

const LEAVES: [Leaf; 2] = [
    Leaf {
        name: "add",
        about: "Add a source to the wiki: copy a file into raw/, or record a URL as a pending \
                source (you or the Chief of Staff only)",
        id: "cli:wiki:add",
        arguments: WikiAddProjection::arguments,
        method: |matches| WikiAddProjection::from_matches(matches).map(Method::WikiAdd),
    },
    Leaf {
        name: "lint",
        about: "Check the wiki: broken links, orphan pages, pages outside index.md and sources \
                not ingested. With problems, post a report to #geral for the Chief of Staff",
        id: "cli:wiki:lint",
        arguments: WikiLintProjection::arguments,
        method: |matches| WikiLintProjection::from_matches(matches).map(Method::WikiLint),
    },
];

pub(crate) fn command() -> Command {
    Command::new("wiki")
        .about("Add sources to the wiki of the workspace and check it over the socket API")
        .subcommand_required(true)
        .subcommands(LEAVES.iter().map(Leaf::command))
}

pub(crate) fn request(args: &[String]) -> Result<Request, ParseError> {
    let cwd = std::env::current_dir().map_err(ParseError::Io)?;
    let mut request = request_in(args, &cwd)?;
    let thread_id = super::channel_bindings::env_value(crate::regents::THREAD_ID_ENV_VAR);
    let thread_token = super::channel_bindings::env_value(crate::regents::THREAD_TOKEN_ENV_VAR);
    match &mut request.method {
        Method::WikiAdd(params) => {
            (params.thread_id, params.thread_token) = (thread_id, thread_token)
        }
        Method::WikiLint(params) => {
            (params.thread_id, params.thread_token) = (thread_id, thread_token)
        }
        _ => {}
    }
    Ok(request)
}

/// The request of a command run in `cwd`: the workspace is the folder that
/// holds `cwd` (as for `channel`), and a file path becomes absolute.
fn request_in(args: &[String], cwd: &Path) -> Result<Request, ParseError> {
    let mut request = projection::group_request(command(), &LEAVES, args)?;
    match &mut request.method {
        Method::WikiAdd(params) => {
            if params.workspace_id.is_none() {
                params.workspace_id = super::channel_bindings::cwd_workspace_id(cwd);
            }
            if !crate::regents::wiki::is_url(params.source.trim()) {
                params.source = cwd.join(&params.source).to_string_lossy().into_owned();
            }
        }
        Method::WikiLint(params) if params.workspace_id.is_none() => {
            params.workspace_id = super::channel_bindings::cwd_workspace_id(cwd);
        }
        _ => {}
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str], cwd: &Path) -> serde_json::Value {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        serde_json::to_value(request_in(&args, cwd).unwrap()).unwrap()
    }

    #[test]
    fn a_relative_file_becomes_absolute_and_a_url_stays() {
        let cwd = Path::new("/tmp/fora");
        assert_eq!(
            parse(&["add", "--workspace", "w1", "notas.pdf"], cwd),
            serde_json::json!({
                "id": "cli:wiki:add", "method": "wiki.add",
                "params": {"workspace_id": "w1", "source": "/tmp/fora/notas.pdf"}
            })
        );
        assert_eq!(
            parse(&["add", "/abs/notas.pdf"], cwd)["params"]["source"],
            "/abs/notas.pdf"
        );
        assert_eq!(
            parse(&["add", "https://example.com/a"], cwd)["params"]["source"],
            "https://example.com/a"
        );
    }
}
