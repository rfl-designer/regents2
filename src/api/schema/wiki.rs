//! Regents wiki: `wiki.add` (#28) and `wiki.lint` (#29).

use serde::{Deserialize, Serialize};

use crate::cli::projection::{cli_params, Field};

cli_params! {
    /// `wiki.add`: a structure command (#21, #28). It adds a source to
    /// `.regents/wiki/raw/`: a copy of a file, or a pending URL.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct WikiAddParams => WikiAddProjection {
        /// Workspace of the wiki: its public ID or the stable ID from
        /// `workspace.toml`. Absent means the active workspace.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workspace_id: Option<String> => Field::new(None)
            .input(super::tabs::workspace_option("WORKSPACE_ID").order(0)),
        /// An `http` or `https` URL, or the absolute path of a file that the
        /// server copies.
        pub source: String => Field::new(String::new())
            .input(crate::cli::wiki_bindings::source()),
        /// The thread that runs the command, from `REGENTS_THREAD_ID`.
        /// Absent means you.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub thread_id: Option<String> => Field::new(Option::<String>::None),
        /// Credential of `thread_id`, from `REGENTS_THREAD_TOKEN`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub thread_token: Option<String> => Field::new(Option::<String>::None),
    }
}

cli_params! {
    /// `wiki.lint` (#29): checks the wiki without an LLM. With problems, the
    /// server posts a report in `#geral` that mentions the Chief of Staff.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct WikiLintParams => WikiLintProjection {
        /// Workspace of the wiki: its public ID or the stable ID from
        /// `workspace.toml`. Absent means the active workspace.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workspace_id: Option<String> => Field::new(None)
            .input(super::tabs::workspace_option("WORKSPACE_ID").order(0)),
        /// The thread that runs the command, from `REGENTS_THREAD_ID`: the
        /// report is a post of its delegation chain. Absent means you.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub thread_id: Option<String> => Field::new(Option::<String>::None),
        /// Credential of `thread_id`, from `REGENTS_THREAD_TOKEN`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub thread_token: Option<String> => Field::new(Option::<String>::None),
    }
}

/// The kind of a problem that the wiki lint found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WikiLintProblemKind {
    /// A page links to a file that does not exist: `target`.
    BrokenLink,
    /// No other page links to the page.
    OrphanPage,
    /// `index.md` does not list the page.
    PageNotInIndex,
    /// No ingestion in `log.md` names the source.
    PendingSource,
    /// A kind that this client does not know.
    #[serde(other)]
    Unknown,
}

/// A problem of the wiki. `path` is relative to `.regents/wiki/`: the page,
/// or the source in `raw/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WikiLintProblem {
    pub kind: WikiLintProblemKind,
    pub path: String,
    /// The link of a broken link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}
