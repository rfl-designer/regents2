//! Thread and agent definition commands (Regents): `thread.list`,
//! `thread.get`, `thread.open`, `thread.resume`, `thread.accept`, `thread.fork`,
//! `thread.direct.open`, `thread.pin` and the `agent.definition.*` commands.

use crate::api::schema::{
    AgentApproval, AgentCliKind, AgentDefinitionAddFromLibraryParams, AgentDefinitionCreateParams,
    AgentDefinitionInfo, AgentDefinitionListParams, AgentDefinitionRemoveParams, AgentIsolation,
    ErrorBody, ResponseResult, ThreadDecisionParams, ThreadDirectOpenParams, ThreadInfo,
    ThreadListParams, ThreadOpenParams, ThreadOriginKind, ThreadState,
};
use crate::app::threads::ThreadPopupError;
use crate::app::App;
use crate::layout::PaneId;
use crate::regents::agents::{self, AgentCli, AgentDefinition, Approval, Isolation};
use crate::regents::pending::{self, Event, Refusal};
use crate::regents::threads::{self, ThreadRecord};

use super::channels::error_body;
use super::responses::{encode_error_body, encode_success};

impl App {
    pub(super) fn handle_thread_list(&mut self, id: String, params: ThreadListParams) -> String {
        match self.list_threads(params) {
            Ok(result) => encode_success(id, result),
            Err(error) => encode_error_body(id, error),
        }
    }

    pub(super) fn handle_agent_definition_list(
        &mut self,
        id: String,
        params: AgentDefinitionListParams,
    ) -> String {
        match self.folder_state_dir(params.workspace_id) {
            Ok((index, state_dir)) => encode_success(
                id,
                ResponseResult::AgentDefinitionList {
                    workspace_id: self.public_workspace_id(index),
                    agents: agents::list(&state_dir)
                        .iter()
                        .map(agent_definition_info)
                        .collect(),
                },
            ),
            Err(error) => encode_error_body(id, error),
        }
    }

    pub(super) fn handle_agent_definition_create(
        &mut self,
        id: String,
        params: AgentDefinitionCreateParams,
    ) -> String {
        match self.create_agent_definition(params) {
            Ok(result) => encode_success(id, result),
            Err(error) => encode_error_body(id, error),
        }
    }

    fn create_agent_definition(
        &mut self,
        params: AgentDefinitionCreateParams,
    ) -> Result<ResponseResult, ErrorBody> {
        let (index, state_dir) = self.folder_state_dir(params.workspace_id)?;
        self.require_structure_caller(
            &state_dir,
            params.thread_id.as_deref(),
            params.thread_token.as_deref(),
            "create an agent",
        )?;
        let agent = agents::create(
            &state_dir,
            agents::NewAgent {
                name: params.name.trim(),
                cli: params.cli.trim(),
                model: params
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty()),
                isolation: params.isolation.as_deref().map(str::trim),
                approval: params.approval.as_deref().map(str::trim),
                role: params.role.as_deref().unwrap_or_default(),
            },
        )
        .map_err(agent_error)?;
        Ok(ResponseResult::AgentDefinitionCreated {
            workspace_id: self.public_workspace_id(index),
            agent: agent_definition_info(&agent),
        })
    }

    pub(super) fn handle_agent_definition_remove(
        &mut self,
        id: String,
        params: AgentDefinitionRemoveParams,
    ) -> String {
        let removed = self
            .folder_state_dir(params.workspace_id)
            .and_then(|(index, state_dir)| {
                self.require_structure_caller(
                    &state_dir,
                    params.thread_id.as_deref(),
                    params.thread_token.as_deref(),
                    "remove an agent",
                )?;
                let name = params.name.trim();
                agents::remove(&state_dir, name).map_err(agent_error)?;
                Ok(ResponseResult::AgentDefinitionRemoved {
                    workspace_id: self.public_workspace_id(index),
                    name: name.to_owned(),
                })
            });
        match removed {
            Ok(result) => encode_success(id, result),
            Err(error) => encode_error_body(id, error),
        }
    }

    pub(super) fn handle_agent_definition_library_list(id: String) -> String {
        let agents = agents::list(&agents::library_root());
        encode_success(
            id,
            ResponseResult::AgentDefinitionLibraryList {
                agents: agents.iter().map(agent_definition_info).collect(),
            },
        )
    }

    pub(super) fn handle_agent_definition_add_from_library(
        &mut self,
        id: String,
        params: AgentDefinitionAddFromLibraryParams,
    ) -> String {
        let added = self
            .folder_state_dir(params.workspace_id)
            .and_then(|(index, state_dir)| {
                self.require_structure_caller(
                    &state_dir,
                    params.thread_id.as_deref(),
                    params.thread_token.as_deref(),
                    "add an agent from the library",
                )?;
                let agent = agents::add_from_library(
                    &agents::library_root(),
                    &state_dir,
                    params.name.trim(),
                )
                .map_err(agent_error)?;
                Ok(ResponseResult::AgentDefinitionCreated {
                    workspace_id: self.public_workspace_id(index),
                    agent: agent_definition_info(&agent),
                })
            });
        match added {
            Ok(result) => encode_success(id, result),
            Err(error) => encode_error_body(id, error),
        }
    }

    /// `thread.accept` and `thread.fork`: the running thread of the
    /// credential decides about its own pending mention, never about the
    /// mention of another thread.
    pub(super) fn handle_thread_decision(
        &mut self,
        id: String,
        params: ThreadDecisionParams,
        decision: Event,
    ) -> String {
        match self.decide_thread_mention(params, decision) {
            Ok(result) => encode_success(id, result),
            Err(error) => encode_error_body(id, error),
        }
    }

    fn decide_thread_mention(
        &mut self,
        params: ThreadDecisionParams,
        decision: Event,
    ) -> Result<ResponseResult, ErrorBody> {
        let (index, state_dir) = self.folder_state_dir(params.workspace_id)?;
        let (Some(thread_id), Some(token)) = (params.thread_id, params.thread_token) else {
            return Err(error_body(
                "invalid_thread_credential",
                format!(
                    "a decision runs from a thread, with {} and {}",
                    crate::regents::THREAD_ID_ENV_VAR,
                    crate::regents::THREAD_TOKEN_ENV_VAR
                ),
            ));
        };
        if self.thread_agent(&state_dir, &thread_id, &token).is_none() {
            return Err(error_body(
                "invalid_thread_credential",
                format!(
                    "the thread credential is not valid for thread {thread_id} of this \
                     workspace, or the thread is no longer running"
                ),
            ));
        }
        let pending = self
            .decide_pending_mention(&state_dir, &thread_id, decision)
            .map_err(|err| error_body(err.code(), err.to_string()))?
            .ok_or_else(|| {
                error_body(
                    "no_pending_mention",
                    format!("no mention waits for thread {thread_id}"),
                )
            })?;
        match pending::answer(decision, pending.phase) {
            Ok(()) => Ok(ResponseResult::ThreadMentionDecided {
                workspace_id: self.public_workspace_id(index),
                thread_id,
                message_id: pending.message_id,
                decision: pending.phase.as_str().to_owned(),
                fork_thread_id: pending.fork_thread_id,
            }),
            Err(Refusal::NotDelivered) => Err(error_body(
                "mention_not_delivered",
                format!(
                    "the mention {} waits for an idle of thread {thread_id}",
                    pending.message_id
                ),
            )),
            Err(Refusal::AlreadyDecided(phase)) => Err(error_body(
                "mention_already_decided",
                format!(
                    "the mention {} is already {}",
                    pending.message_id,
                    phase.as_str()
                ),
            )),
        }
    }

    pub(super) fn handle_thread_open(&mut self, id: String, params: ThreadOpenParams) -> String {
        let opened = self
            .folder_state_dir(params.workspace_id)
            .and_then(|(_, state_dir)| {
                self.open_thread_popup(&state_dir, &params.thread_id)
                    .map_err(|err| {
                        let (code, message) = match err {
                            ThreadPopupError::PopupOpen => {
                                ("popup_already_open", "another popup is open")
                            }
                            ThreadPopupError::NotFound => {
                                ("thread_not_found", "the workspace has no such thread")
                            }
                            ThreadPopupError::NoOutput => (
                                "thread_output_not_found",
                                "the thread is not running and recorded no output",
                            ),
                            ThreadPopupError::CannotStart => {
                                ("popup_failed", "cannot open the thread popup")
                            }
                        };
                        error_body(code, message.to_owned())
                    })
            });
        match opened {
            Ok(()) => encode_success(id, ResponseResult::Ok {}),
            Err(error) => encode_error_body(id, error),
        }
    }

    /// The thread index of the workspace at `index` for the client snapshot,
    /// newest first, from the cached registry.
    pub(crate) fn workspace_thread_infos(&self, index: usize) -> Vec<ThreadInfo> {
        let Some(binding) = self.state.workspaces[index].folder.as_ref() else {
            return Vec::new();
        };
        let state_dir = binding.root.join(crate::regents::folder::STATE_DIR);
        self.workspace_thread_records(index)
            .iter()
            .map(|record| self.live_thread_info(&state_dir, record.clone()))
            .collect()
    }

    fn live_thread_info(&self, state_dir: &std::path::Path, record: ThreadRecord) -> ThreadInfo {
        let pane_id = self.running_thread_pane_id(state_dir, &record.id);
        // A hidden pane is never seen, so its idle state is not "done".
        let agent_status = self
            .running_thread_agent_state(state_dir, &record.id)
            .map(|state| crate::app::api_helpers::pane_agent_status(state, true));
        ThreadInfo {
            agent_status,
            ..thread_info(record, pane_id)
        }
    }

    pub(super) fn handle_thread_get(&mut self, id: String, params: ThreadOpenParams) -> String {
        match self.get_thread(params) {
            Ok(result) => encode_success(id, result),
            Err(error) => encode_error_body(id, error),
        }
    }

    /// `thread.resume`: an explicit resume of an interrupted thread (#19).
    /// The result is the thread as `thread.get` shows it, queued or active.
    pub(super) fn handle_thread_resume(&mut self, id: String, params: ThreadOpenParams) -> String {
        let resumed = self
            .folder_state_dir(params.workspace_id.clone())
            .and_then(|(index, state_dir)| {
                self.resume_interrupted_thread(index, &state_dir, params.thread_id.trim())
                    .map_err(|(code, message)| error_body(code, message))
            })
            .and_then(|()| self.get_thread(params));
        match resumed {
            Ok(result) => encode_success(id, result),
            Err(error) => encode_error_body(id, error),
        }
    }

    /// Interrupts the threads that run in a pane of the layout, for a live
    /// handoff, and stops their CLIs (#26, #27). `thread resume` resumes
    /// each one. The pane of a direct conversation closes; the pane of a
    /// pinned thread stays as a shell, as after a restart.
    pub(crate) fn release_layout_threads_for_handoff(&mut self) {
        for (pane_id, pinned) in self.interrupt_layout_threads() {
            self.release_thread_layout_pane(pane_id, pinned);
        }
    }

    /// Stops the CLI of a thread that no longer runs in the pane of the
    /// layout `pane_id`. The pane closes, or stays as a shell when `keep` or
    /// when it is the last pane of its workspace: the server does not close
    /// a workspace or ask for a confirmation for a thread.
    pub(crate) fn release_thread_layout_pane(&mut self, pane_id: PaneId, keep: bool) {
        let Some((ws_idx, pane)) = self.find_pane(pane_id) else {
            return;
        };
        if self.state.workspaces[ws_idx].is_background_pane(pane_id) {
            return;
        }
        if keep || self.state.close_pane_would_close_workspace(ws_idx, pane_id) {
            let terminal_id = pane.attached_terminal_id.clone();
            // The exit of the stopped CLI does not close the shell pane.
            self.expected_thread_exits.insert(pane_id);
            self.shutdown_terminal_runtime(terminal_id);
            if !self.respawn_shell_for_launch_pane(pane_id, false) {
                tracing::warn!("cannot start a shell in the pane of a thread");
            }
            return;
        }
        let Some(public_pane_id) = self.public_pane_id(ws_idx, pane_id) else {
            return;
        };
        let target = crate::api::schema::PaneTarget {
            pane_id: public_pane_id,
        };
        if let Err(response) = self.close_pane(String::new(), &target) {
            tracing::warn!(%response, "cannot close the pane of a thread");
        }
    }

    /// `thread.pin`: moves a running thread into the layout (#27). The
    /// result is the thread as `thread.get` shows it.
    pub(super) fn handle_thread_pin(&mut self, id: String, params: ThreadOpenParams) -> String {
        let pinned = self
            .folder_state_dir(params.workspace_id.clone())
            .and_then(|(_, state_dir)| {
                self.pin_thread(&state_dir, params.thread_id.trim())
                    .map_err(|(code, message)| error_body(code, message))
            })
            .and_then(|()| self.get_thread(params));
        match pinned {
            Ok(result) => encode_success(id, result),
            Err(error) => encode_error_body(id, error),
        }
    }

    /// `thread.direct.open`: a direct conversation with an agent (#26). The
    /// result is the new thread as `thread.get` shows it.
    pub(super) fn handle_thread_direct_open(
        &mut self,
        id: String,
        params: ThreadDirectOpenParams,
    ) -> String {
        let opened = self
            .folder_state_dir(params.workspace_id.clone())
            .and_then(|(index, state_dir)| {
                self.open_direct_conversation(index, &state_dir, params.name.trim())
                    .map_err(|(code, message)| error_body(code, message))
            })
            .and_then(|thread_id| {
                self.get_thread(ThreadOpenParams {
                    workspace_id: params.workspace_id,
                    thread_id,
                })
            });
        match opened {
            Ok(result) => encode_success(id, result),
            Err(error) => encode_error_body(id, error),
        }
    }

    fn get_thread(&mut self, params: ThreadOpenParams) -> Result<ResponseResult, ErrorBody> {
        let (index, state_dir) = self.folder_state_dir(params.workspace_id)?;
        let chain: Vec<ThreadInfo> = threads::registry(&state_dir)
            .chain(params.thread_id.trim())
            .map_err(|err| error_body(err.code(), err.to_string()))?
            .into_iter()
            .map(|record| self.live_thread_info(&state_dir, record))
            .collect();
        let thread = chain.last().cloned().ok_or_else(|| {
            error_body(
                "thread_not_found",
                "the workspace has no such thread".to_owned(),
            )
        })?;
        Ok(ResponseResult::ThreadInfo {
            workspace_id: self.public_workspace_id(index),
            thread,
            chain,
        })
    }

    fn list_threads(&mut self, params: ThreadListParams) -> Result<ResponseResult, ErrorBody> {
        let (index, state_dir) = self.folder_state_dir(params.workspace_id)?;
        let records = threads::registry(&state_dir).list().map_err(|err| {
            tracing::warn!(%err, "thread registry error");
            error_body(err.code(), err.to_string())
        })?;
        let threads = records
            .into_iter()
            .map(|record| self.live_thread_info(&state_dir, record))
            .collect();
        Ok(ResponseResult::ThreadList {
            workspace_id: self.public_workspace_id(index),
            threads,
        })
    }
}

fn thread_info(record: ThreadRecord, pane_id: Option<String>) -> ThreadInfo {
    ThreadInfo {
        id: record.id,
        agent: record.agent,
        cli: record.cli.map_or(AgentCliKind::Unknown, cli_kind),
        origin: match record.origin {
            threads::ThreadOrigin::Channel => ThreadOriginKind::Channel,
            threads::ThreadOrigin::Direct => ThreadOriginKind::Direct,
            threads::ThreadOrigin::Unknown => ThreadOriginKind::Unknown,
        },
        channel: record.channel,
        origin_message_id: record.origin_message_id,
        opener_thread_id: record.opener_thread_id,
        depth: record.depth,
        isolation: record.isolation.map(isolation_kind),
        worktree_path: record
            .worktree
            .map(|path| path.to_string_lossy().into_owned()),
        end_reason: record.end_reason,
        state: match record.state {
            threads::ThreadState::Queued => ThreadState::Queued,
            threads::ThreadState::Active => ThreadState::Active,
            threads::ThreadState::Done => ThreadState::Done,
            threads::ThreadState::Interrupted => ThreadState::Interrupted,
            threads::ThreadState::Failed => ThreadState::Failed,
            threads::ThreadState::Unknown => ThreadState::Unknown,
        },
        agent_status: None,
        session_id: record.session_id,
        turn: record.turn,
        queue_position: record.queue_position,
        pane_id,
        created_at: record.created_at,
        updated_at: record.updated_at,
    }
}

fn agent_definition_info(agent: &AgentDefinition) -> AgentDefinitionInfo {
    AgentDefinitionInfo {
        name: agent.name.clone(),
        cli: cli_kind(agent.cli),
        model: agent.model.clone(),
        isolation: isolation_kind(agent.isolation),
        approval: match agent.approval {
            Approval::Default => AgentApproval::Default,
            Approval::Auto => AgentApproval::Auto,
        },
        reserved: agent.reserved,
    }
}

fn cli_kind(cli: AgentCli) -> AgentCliKind {
    match cli {
        AgentCli::Claude => AgentCliKind::Claude,
        AgentCli::Codex => AgentCliKind::Codex,
        AgentCli::Agy => AgentCliKind::Agy,
    }
}

fn isolation_kind(isolation: Isolation) -> AgentIsolation {
    match isolation {
        Isolation::Shared => AgentIsolation::Shared,
        Isolation::Worktree => AgentIsolation::Worktree,
    }
}

fn agent_error(err: agents::AgentError) -> ErrorBody {
    if let agents::AgentError::Storage(message) = &err {
        tracing::warn!(%message, "agent storage error");
    }
    error_body(err.code(), err.to_string())
}
