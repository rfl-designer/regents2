//! Regents wiki: `wiki.add` (#28).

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
