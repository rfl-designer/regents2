//! Regents thread runtime (ADR-0001, ADR-0004). A mention opens a thread: the
//! agent CLI runs in a background pane of the workspace, outside every tab,
//! so it keeps output parsing and agent detection but never causes
//! presentation work. The thread registry in the workspace folder records
//! it. When the agent finishes its turn, the CLI process ends and the thread
//! keeps its CLI session. A threaded reply to a message of a done thread
//! resumes that session in the next turn of the same thread (#14). After a
//! restart, an active thread is interrupted; only `thread resume` or a
//! threaded reply resumes it (#19). A new
//! mention of the agent of an active thread, in its channel, waits for the
//! decision of that thread (#17, `pending`). A direct conversation (#26) is
//! a thread that you open with an agent: its CLI runs in a visible pane of
//! the layout and you talk to it directly. It takes no slot, posts nothing to
//! a channel, and ends done, with its session, when its pane closes. A
//! restart or a handoff interrupts it, and `thread resume` opens it again in a
//! new pane of the layout. A pinned thread (#27) is a thread whose background
//! pane moved, with its process, into the layout; it stays the same thread.
//! A restart or a handoff interrupts it too, and its pane stays in the layout
//! as a shell.

mod pending;

use std::path::{Path, PathBuf};

use crate::api::schema::{EventData, EventEnvelope, EventKind, WikiLintProblem};
use crate::app::actions::PaneStateUpdate;
use crate::app::App;
use crate::layout::PaneId;
use crate::pane::{PaneLaunchEnv, PaneState};
use crate::regents::adapter;
use crate::regents::agents::{self, AgentCli, AgentDefinition, Isolation};
use crate::regents::channel::{
    self, Author, AuthorKind, Capture, Channel, Message, NewMessage, ReadRange,
};
use crate::regents::threads::{
    self, Admission, NewThread, ThreadOrigin, ThreadProgress, ThreadRecord, ThreadState, ThreadStep,
};
use crate::regents::wiki;
use crate::terminal::{TerminalId, TerminalRuntime, TerminalState};

use crate::regents::{THREAD_ID_ENV_VAR, THREAD_TOKEN_ENV_VAR, WORKSPACE_ID_ENV_VAR};

const PANE_CLOSED: &str = "its pane closed";
/// Newest threads of each workspace in the thread index.
/// shortcut: older threads are not in the index; page through `thread.list`
/// when the index must show the whole history.
pub(crate) const INDEX_THREADS: usize = 50;
/// Lines of the last output that an ended thread keeps.
const OUTPUT_LINES: usize = 1000;
const SERVER_HANDOFF: &str = "the server handed off to a new process";
const SERVER_RESTARTED: &str = "the server that ran it stopped";
const WORKSPACE_CLOSED: &str = "the workspace closed";
/// The channel of a wiki lint report without a channel of its own (#29).
pub(crate) const LINT_CHANNEL: &str = "geral";
/// Most queued threads that one drain takes: each step starts a thread or
/// ends one that cannot start, and the next admission point goes on.
const MAX_DRAIN_STEPS: usize = 64;

/// A thread whose agent CLI runs.
#[derive(Debug)]
pub(crate) struct RunningThread {
    /// `.regents` of the workspace that owns the thread registry.
    pub(crate) state_dir: PathBuf,
    pub(crate) thread_id: String,
    /// Agent name: the author of the messages that the thread posts.
    pub(crate) agent: String,
    /// Credential in `THREAD_TOKEN_ENV_VAR`. Only memory keeps it: a thread
    /// does not survive a server restart or handoff.
    pub(crate) token: String,
    terminal_id: TerminalId,
    progress: ThreadProgress,
    cli: Option<AgentCli>,
    session_id: Option<String>,
    /// Channel of the mention that opened the thread.
    channel: Option<String>,
    /// Turn of the CLI session that runs, and the message that started it:
    /// a post of the thread after it is the reply of the turn.
    turn: u32,
    turn_message_id: Option<u64>,
    /// The turn that runs is the decision about a pending mention: its
    /// reply is no reply to the channel, unless the thread accepts.
    decision_turn: bool,
    /// A direct conversation: its pane is a pane of the layout, which herdr
    /// closes, and an idle does not end it.
    direct: bool,
    /// Pinned (#27): its pane moved from the background into the layout.
    /// The thread ends as before, and its pane then closes.
    pinned: bool,
    /// `wiki::fingerprint` at the start of a thread of the Chief of Staff:
    /// a different one at its end runs the wiki lint (#29).
    wiki_before: Option<u64>,
}

impl RunningThread {
    /// Its CLI runs in a pane of the layout, not in a background pane.
    fn in_layout(&self) -> bool {
        self.direct || self.pinned
    }
}

/// The first prompt of a thread opened by `message`: the mention and the
/// `adapter::RECENT_MESSAGES` most recent messages of the channel.
pub(crate) fn mention_prompt(
    channel: &Channel,
    message: &Message,
    worktree_wiki: Option<&Path>,
) -> String {
    let recent = match channel.read(ReadRange {
        before: Some(message.id.saturating_add(1)),
        limit: Some(adapter::RECENT_MESSAGES),
    }) {
        Ok(recent) => recent,
        Err(err) => {
            tracing::warn!(%err, "cannot read the channel for a thread prompt");
            vec![message.clone()]
        }
    };
    adapter::initial_prompt(message, &recent, worktree_wiki)
}

impl App {
    /// Admits one thread for each agent that `message` mentions, except
    /// `replied_agent`, whose thread the message answers, and the author of
    /// the message, then drains the queue. A thread that cannot be admitted
    /// is logged; the message stays posted. A message posted from a thread
    /// delegates (#18): each new thread records that thread as its opener,
    /// one level deeper. Past `max_delegation_depth` the message opens no
    /// thread and says so in the channel.
    pub(crate) fn open_mention_threads(
        &mut self,
        ws_idx: usize,
        state_dir: &Path,
        message: &Message,
        agents: &[AgentDefinition],
        replied_agent: Option<&str>,
    ) {
        let author = (message.author.kind == AuthorKind::Agent).then_some(&message.author.id);
        let mentioned: Vec<&AgentDefinition> = message
            .mentions
            .iter()
            .filter(|name| replied_agent != Some(name.as_str()) && author != Some(*name))
            .filter_map(|name| agents.iter().find(|agent| &agent.name == name))
            .collect();
        if mentioned.is_empty() {
            return;
        }
        let delegation = match delegation(state_dir, message.origin_thread_id.as_deref()) {
            Ok(delegation) => delegation,
            Err(body) => {
                self.post_system_message(
                    Some(ws_idx),
                    state_dir,
                    &message.channel,
                    message.origin_thread_id.as_deref(),
                    body,
                );
                return;
            }
        };
        for agent in mentioned {
            if let Err(err) = self.admit_mention(state_dir, agent, message, delegation.clone()) {
                tracing::warn!(agent = %agent.name, %err, "cannot admit a thread");
            }
        }
        self.drain_thread_queue(state_dir);
    }

    /// Admits a thread of `name`, the default agent of the channel of
    /// `message`, a human message without a mention, then drains the queue.
    /// A default agent that the workspace no longer has says so in the
    /// channel.
    pub(crate) fn open_default_agent_thread(
        &mut self,
        ws_idx: usize,
        state_dir: &Path,
        message: &Message,
        agents: &[AgentDefinition],
        name: &str,
    ) {
        match agents.iter().find(|agent| agent.name == name) {
            Some(agent) => {
                if let Err(err) = self.admit_mention(state_dir, agent, message, (None, 1)) {
                    tracing::warn!(agent = %agent.name, %err, "cannot admit a thread");
                }
            }
            None => self.post_system_message(
                Some(ws_idx),
                state_dir,
                &message.channel,
                None,
                format!(
                    "o agente padrão @{name} de #{} não é um agente deste workspace",
                    message.channel
                ),
            ),
        }
        self.drain_thread_queue(state_dir);
    }

    /// The admission of a mention of `agent`: a new queued thread, the
    /// mention moves the anchor of its queued thread in the channel, or it
    /// waits for the decision of an active thread of the agent there.
    /// `(opener, depth)` places a new thread in its delegation chain.
    fn admit_mention(
        &mut self,
        state_dir: &Path,
        agent: &AgentDefinition,
        origin: &Message,
        (opener_thread_id, depth): (Option<String>, u32),
    ) -> Result<(), String> {
        let thread = NewThread {
            agent: agent.name.clone(),
            cli: agent.cli,
            origin: ThreadOrigin::Channel,
            channel: Some(origin.channel.clone()),
            origin_message_id: Some(origin.id),
            opener_thread_id,
            depth,
            isolation: agent.isolation,
            session_id: adapter::new_session_id(agent.cli),
        };
        let now = time::OffsetDateTime::now_utc();
        // A delegated mention never waits for an active thread: an accept
        // would absorb it without depth, and two agents could loop (#18).
        let decide_by = match origin.origin_thread_id {
            Some(_) => None,
            None => self.mention_decision_deadline(state_dir, agent.cli, now),
        };
        let admission = threads::registry(state_dir)
            .admit_mention(thread, decide_by, now)
            .map_err(|err| err.to_string())?;
        match &admission {
            Admission::Absorbed(thread_id) => {
                tracing::info!(thread = %thread_id, message = origin.id, "a queued thread absorbed a mention");
            }
            Admission::Pending(thread_id) => {
                tracing::info!(thread = %thread_id, message = origin.id, "a mention waits for an active thread");
            }
            Admission::Queued(_) => {}
        }
        self.refresh_folder_threads();
        Ok(())
    }

    /// Starts the queued threads of the workspace whose state directory is
    /// `state_dir`, oldest first, while fewer than `max_active_threads` take
    /// a slot. Every end of a thread calls it, and so do the admissions and
    /// the folder checks. It reads the manifest and the registry: never call
    /// it from render. A closed workspace fails its queued threads; a
    /// disconnected one keeps them.
    pub(crate) fn drain_thread_queue(&mut self, state_dir: &Path) {
        let Some(ws_idx) = self.folder_workspace_index(state_dir) else {
            self.fail_queued_threads(state_dir, WORKSPACE_CLOSED);
            return;
        };
        if self.is_disconnected_workspace(ws_idx) {
            return;
        }
        let root = state_dir.parent().unwrap_or(state_dir);
        let limit = match crate::regents::folder::read_manifest(root) {
            Ok(manifest) => manifest.max_active_threads,
            Err(err) => {
                tracing::warn!(%err, "the thread queue waits for a valid workspace.toml");
                return;
            }
        };
        let registry = threads::registry(state_dir);
        for _ in 0..MAX_DRAIN_STEPS {
            match registry.promote_next(limit, time::OffsetDateTime::now_utc()) {
                Ok(Some((queued, promoted))) => {
                    self.start_queued_turn(ws_idx, state_dir, queued, promoted);
                }
                Ok(None) => return,
                Err(err) => {
                    tracing::warn!(%err, "cannot take a thread from the queue");
                    return;
                }
            }
        }
    }

    /// The open workspace whose folder has the state directory `state_dir`.
    fn folder_workspace_index(&self, state_dir: &Path) -> Option<usize> {
        self.state.workspaces.iter().position(|workspace| {
            workspace.folder.as_ref().is_some_and(|binding| {
                binding.root.join(crate::regents::folder::STATE_DIR) == state_dir
            })
        })
    }

    /// Starts the turn of `promoted`, a thread that just left the queue as
    /// `queued`. A new thread that cannot start fails; a resume that cannot
    /// start is done again in its previous turn. Both say why in the channel.
    fn start_queued_turn(
        &mut self,
        ws_idx: usize,
        state_dir: &Path,
        queued: ThreadRecord,
        promoted: ThreadRecord,
    ) {
        let resumed = queued.turn_message_id.is_some();
        let (thread_id, agent, channel, turn) = (
            promoted.id.clone(),
            promoted.agent.clone(),
            promoted.channel.clone(),
            promoted.turn,
        );
        let workspace_stable_id = self.workspace_stable_id(ws_idx);
        let started = thread_cwd(
            state_dir,
            &self.state.worktree_directory,
            &workspace_stable_id,
            &promoted,
        )
        .and_then(|cwd| Ok((queued_turn_argv(state_dir, &cwd, &queued)?, cwd)))
        .and_then(|(argv, cwd)| self.start_thread(ws_idx, state_dir, promoted, cwd, &argv, false));
        let registry = threads::registry(state_dir);
        let body = match started {
            Ok(_) if resumed => {
                let message_id = queued.queued_message_id.unwrap_or_default();
                tracing::info!(thread = %thread_id, turn, message = message_id, "resumed a thread");
                self.emit_event(EventEnvelope {
                    event: EventKind::ThreadResumed,
                    data: EventData::ThreadResumed {
                        workspace_id: self.public_workspace_id(ws_idx),
                        thread_id,
                        turn,
                        message_id,
                    },
                });
                return;
            }
            Ok(_) => return,
            Err(reason) if resumed => {
                if let Err(err) = registry.undo_resume(&queued, time::OffsetDateTime::now_utc()) {
                    // No pane runs it: an active row would take a slot.
                    tracing::warn!(thread = %thread_id, %err, "cannot undo the thread resume");
                    record_state(&registry, &thread_id, ThreadState::Done, None);
                }
                format!("a thread {thread_id} de @{agent} não foi retomada: {reason}")
            }
            Err(reason) => {
                record_state(&registry, &thread_id, ThreadState::Failed, Some(&reason));
                format!("a thread de @{agent} não iniciou: {reason}")
            }
        };
        self.refresh_folder_threads();
        if let Some(channel) = &channel {
            self.post_system_message(Some(ws_idx), state_dir, channel, Some(&thread_id), body);
        }
    }

    /// Ends the queued threads of `state_dir` as failed with `reason`, and
    /// says so in their channels.
    fn fail_queued_threads(&mut self, state_dir: &Path, reason: &str) {
        let failed = threads::registry(state_dir)
            .fail_queued(reason, time::OffsetDateTime::now_utc())
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "cannot end the queued threads");
                Vec::new()
            });
        for (thread_id, agent, channel) in &failed {
            if let Some(channel) = channel {
                self.post_system_message(
                    None,
                    state_dir,
                    channel,
                    Some(thread_id),
                    format!("a thread de @{agent} falhou: {reason}"),
                );
            }
        }
        if !failed.is_empty() {
            self.refresh_folder_threads();
        }
    }

    /// The folder checks of the thread queue. The first check of a folder
    /// in this process marks interrupted the active threads that no pane of
    /// this process runs: the server that ran them stopped. Then each queue
    /// drains, so a higher limit applies at the next check.
    pub(crate) fn check_folder_thread_queues(&mut self) {
        let folders: Vec<(String, PathBuf)> = self
            .state
            .workspaces
            .iter()
            .filter_map(|workspace| workspace.folder.as_ref())
            .filter(|binding| !self.disconnected_folders.contains(&binding.id))
            .map(|binding| {
                (
                    binding.id.clone(),
                    binding.root.join(crate::regents::folder::STATE_DIR),
                )
            })
            .collect();
        for (folder_id, state_dir) in folders {
            if self.recovered_thread_folders.insert(folder_id) {
                self.interrupt_orphan_threads(&state_dir);
            }
            self.tick_pending_mentions(&state_dir);
            self.drain_thread_queue(&state_dir);
        }
    }

    /// Marks interrupted the active threads of `state_dir`, direct
    /// conversations too, that no pane of this process runs.
    fn interrupt_orphan_threads(&mut self, state_dir: &Path) {
        let registry = threads::registry(state_dir);
        let orphans: Vec<ThreadRecord> = registry
            .list()
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "cannot list the active threads");
                Vec::new()
            })
            .into_iter()
            .filter(|record| record.state == ThreadState::Active)
            .filter(|record| self.running_thread_pane_id(state_dir, &record.id).is_none())
            .collect();
        for record in orphans {
            self.interrupt_thread(
                state_dir,
                &record.id,
                &record.agent,
                record.channel.as_deref(),
                SERVER_RESTARTED,
            );
        }
        self.refresh_folder_threads();
    }

    /// Compare-and-set of an interruption: the thread becomes interrupted
    /// with `reason` and says so in its channel, once, when it is still
    /// active.
    fn interrupt_thread(
        &mut self,
        state_dir: &Path,
        thread_id: &str,
        agent: &str,
        channel: Option<&str>,
        reason: &str,
    ) {
        match threads::registry(state_dir).interrupt(
            thread_id,
            reason,
            time::OffsetDateTime::now_utc(),
        ) {
            Ok(true) => {}
            Ok(false) => return,
            Err(err) => {
                tracing::warn!(thread = %thread_id, %err, "cannot record the thread interruption");
                return;
            }
        }
        let Some(channel) = channel else {
            return;
        };
        self.post_system_message(
            self.folder_workspace_index(state_dir),
            state_dir,
            channel,
            Some(thread_id),
            format!("a thread de @{agent} foi interrompida: {reason}"),
        );
    }

    /// Records `thread` as active outside the queue and starts `argv` for it
    /// in a background pane: tests only, as a thread that holds a slot.
    #[cfg(test)]
    fn launch_thread(
        &mut self,
        ws_idx: usize,
        state_dir: &Path,
        thread: NewThread,
        argv: &[String],
    ) -> Result<PaneId, String> {
        let registry = threads::registry(state_dir);
        let thread = registry
            .create(thread, time::OffsetDateTime::now_utc())
            .map_err(|err| err.to_string())?;
        let thread_id = thread.id.clone();
        let folder = state_dir.parent().unwrap_or(state_dir).to_path_buf();
        self.start_thread(ws_idx, state_dir, thread, folder, argv, false)
            .inspect_err(|reason| {
                record_state(&registry, &thread_id, ThreadState::Failed, Some(reason));
                self.refresh_folder_threads();
            })
    }

    /// Starts `argv` for the active thread `thread` in a pane that runs in
    /// `cwd`: a background pane, or a pane of the layout for a `direct`
    /// conversation. The error is why the CLI did not start.
    fn start_thread(
        &mut self,
        ws_idx: usize,
        state_dir: &Path,
        thread: threads::ThreadRecord,
        cwd: PathBuf,
        argv: &[String],
        direct: bool,
    ) -> Result<PaneId, String> {
        #[cfg(test)]
        let argv = &match &self.test_thread_prefix {
            Some(prefix) => prefix.iter().chain(argv).cloned().collect::<Vec<_>>(),
            None => argv.to_vec(),
        };
        let workspace_stable_id = self.workspace_stable_id(ws_idx);
        let token: String = crate::regents::random_bytes(b"thread-token")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let env = vec![
            (THREAD_ID_ENV_VAR.to_owned(), thread.id.clone()),
            (THREAD_TOKEN_ENV_VAR.to_owned(), token.clone()),
            (WORKSPACE_ID_ENV_VAR.to_owned(), workspace_stable_id),
        ];
        let title = Some(format!("@{} · {}", thread.agent, thread.id));
        let wiki_before = agents::list(state_dir)
            .iter()
            .any(|agent| agent.reserved && agent.name == thread.agent)
            .then(|| wiki::fingerprint(&state_dir.join("wiki")));
        let launched = if direct {
            self.spawn_layout_pane(ws_idx, cwd, argv, env, title)
        } else {
            self.spawn_background_pane(ws_idx, cwd, argv, env, title)
        };
        self.refresh_folder_threads();
        match launched {
            Ok((pane_id, terminal_id)) => {
                self.running_threads.insert(
                    pane_id,
                    RunningThread {
                        state_dir: state_dir.to_path_buf(),
                        thread_id: thread.id,
                        agent: thread.agent,
                        token,
                        terminal_id,
                        progress: ThreadProgress::default(),
                        cli: thread.cli,
                        session_id: thread.session_id,
                        channel: thread.channel,
                        turn: thread.turn,
                        turn_message_id: thread.turn_message_id,
                        decision_turn: false,
                        direct,
                        pinned: false,
                        wiki_before,
                    },
                );
                Ok(pane_id)
            }
            Err(err) => Err(format!("cannot start {}: {err}", argv[0])),
        }
    }

    /// A threaded reply: `reply`, a human post that answers a message of an
    /// agent thread, resumes that thread when it is done or interrupted. The result is the
    /// agent of the answered thread, which a mention in `reply` then does
    /// not open again; `None` means that `reply` is not a threaded reply and
    /// follows the normal routing. A thread that does not resume says why in
    /// the channel. A post of a thread resumes nothing; its mentions
    /// delegate (#18).
    pub(crate) fn resume_replied_thread(
        &mut self,
        ws_idx: usize,
        state_dir: &Path,
        channel: &Channel,
        reply: &Message,
        agents: &[AgentDefinition],
    ) -> Option<String> {
        let replied_id = reply.reply_to?;
        if reply.origin_thread_id.is_some() {
            return None;
        }
        let replied = read_message(channel, replied_id)?;
        if replied.author.kind != AuthorKind::Agent {
            return None;
        }
        let thread_id = replied.origin_thread_id?;
        let refusal =
            match self.resume_thread(ws_idx, state_dir, channel, Some(reply), &thread_id, agents) {
                Ok(_) => return Some(replied.author.id),
                Err(refusal) => refusal,
            };
        let (body, link) = match &refusal {
            Refusal::Running(body) | Refusal::Ended(body) => {
                (body.clone(), Some(thread_id.as_str()))
            }
            Refusal::NoThread(body) => (body.clone(), None),
        };
        self.post_system_message(Some(ws_idx), state_dir, channel.name(), link, body);
        // The thread runs: it reads the reply in the channel. Otherwise a
        // mention in the reply opens a new thread.
        matches!(refusal, Refusal::Running(_)).then_some(replied.author.id)
    }

    /// `thread resume`: the explicit resume of the interrupted thread
    /// `thread_id`. A system message in its channel says so and starts the
    /// resumed turn; a direct conversation resumes in a new pane of the
    /// layout. The error is `(code, message)`.
    pub(crate) fn resume_interrupted_thread(
        &mut self,
        ws_idx: usize,
        state_dir: &Path,
        thread_id: &str,
    ) -> Result<(), (&'static str, String)> {
        let record = threads::registry(state_dir)
            .get(thread_id)
            .map_err(|err| (err.code(), err.to_string()))?
            .ok_or_else(|| {
                (
                    "thread_not_found",
                    "the workspace has no such thread".to_owned(),
                )
            })?;
        if record.state != ThreadState::Interrupted {
            return Err((
                "thread_not_interrupted",
                format!("thread {thread_id} is not interrupted"),
            ));
        }
        if record.origin == ThreadOrigin::Direct {
            return self.resume_direct_conversation(ws_idx, state_dir, record);
        }
        let channel = record
            .channel
            .as_deref()
            .ok_or_else(|| "the thread has no channel".to_owned())
            .and_then(|name| channel::open(state_dir, name).map_err(|err| err.to_string()))
            .map_err(|err| ("thread_not_resumed", err))?;
        let agents = agents::list(state_dir);
        self.resume_thread(ws_idx, state_dir, &channel, None, thread_id, &agents)
            .map_err(
                |(Refusal::Running(body) | Refusal::Ended(body) | Refusal::NoThread(body))| {
                    ("thread_not_resumed", body)
                },
            )
    }

    /// The admission of the resume of the done or interrupted thread
    /// `thread_id` by `reply`, or by a system message that says so without
    /// one: the thread enters the queue for its next turn, and the drain
    /// starts it. The error says why it did not resume.
    fn resume_thread(
        &mut self,
        ws_idx: usize,
        state_dir: &Path,
        channel: &Channel,
        reply: Option<&Message>,
        thread_id: &str,
        agents: &[AgentDefinition],
    ) -> Result<(), Refusal> {
        let registry = threads::registry(state_dir);
        let record = registry
            .get(thread_id)
            .map_err(|err| Refusal::Ended(format!("a thread {thread_id} não foi retomada: {err}")))?
            .ok_or_else(|| {
                Refusal::NoThread(format!("a thread {thread_id} não existe neste workspace"))
            })?;
        let agent = record.agent.clone();
        let new_thread = format!("mencione @{agent} para abrir uma thread nova");
        let ended = |body: String| Err(Refusal::Ended(body));
        match record.state {
            ThreadState::Done | ThreadState::Interrupted => {}
            ThreadState::Active | ThreadState::Queued => {
                return Err(Refusal::Running(still_running(&agent, thread_id)));
            }
            ThreadState::Failed => {
                return ended(format!(
                    "a thread {thread_id} de @{agent} falhou e não é retomada; {new_thread}"
                ));
            }
            ThreadState::Unknown => {
                return ended(format!(
                    "a thread {thread_id} de @{agent} tem um estado desconhecido e não é retomada"
                ));
            }
        }
        let not_resumed = |reason: &str| {
            Refusal::Ended(format!(
                "a thread {thread_id} de @{agent} não foi retomada: {reason}"
            ))
        };
        // Message IDs are per channel: a turn anchor of another channel
        // means nothing here.
        if record.channel.as_deref() != Some(channel.name()) {
            let home = record.channel.as_deref().unwrap_or_default();
            return Err(not_resumed(&format!(
                "the thread belongs to #{home}; reply there"
            )));
        }
        self.resumable_definition(&record, agents)?;
        // At most one queued thread per agent and channel.
        match registry.queued_thread(&agent, channel.name()) {
            Ok(Some(queued)) => {
                return Err(Refusal::Running(format!(
                    "@{agent} já tem a thread {queued} na fila; a resposta fica no canal"
                )));
            }
            Ok(None) => {}
            Err(err) => return Err(not_resumed(&err.to_string())),
        }
        let anchor = match reply {
            Some(reply) => reply.id,
            None => {
                let message = channel
                    .post_system(
                        format!("a thread {thread_id} de @{agent} foi retomada"),
                        Some(thread_id.to_owned()),
                        time::OffsetDateTime::now_utc(),
                    )
                    .map_err(|err| not_resumed(&err.to_string()))?;
                let id = message.id;
                self.announce_channel_message(ws_idx, message);
                id
            }
        };
        registry
            .admit_resume(
                thread_id,
                record.turn,
                anchor,
                time::OffsetDateTime::now_utc(),
            )
            .map_err(|err| not_resumed(&err.to_string()))?
            .ok_or_else(|| Refusal::Running(still_running(&agent, thread_id)))?;
        self.refresh_folder_threads();
        self.drain_thread_queue(state_dir);
        Ok(())
    }

    /// The definition that resumes the CLI session of `record`, a done or
    /// interrupted thread: the error says why the session does not resume.
    fn resumable_definition<'a>(
        &self,
        record: &ThreadRecord,
        agents: &'a [AgentDefinition],
    ) -> Result<&'a AgentDefinition, Refusal> {
        let (thread_id, agent) = (&record.id, &record.agent);
        let not_resumed = |reason: &str| {
            Refusal::Ended(format!(
                "a thread {thread_id} de @{agent} não foi retomada: {reason}"
            ))
        };
        let Some(definition) = agents.iter().find(|definition| definition.name == *agent) else {
            return Err(Refusal::Ended(format!(
                "@{agent} não é mais um agente deste workspace; a thread {thread_id} não é retomada"
            )));
        };
        if record.cli != Some(definition.cli) {
            return Err(not_resumed(
                "the agent CLI changed after the thread started",
            ));
        }
        match record.isolation {
            Some(Isolation::Shared) => {}
            // The resumed turn runs in the same worktree (`thread_cwd`).
            Some(Isolation::Worktree) => {
                if !record.worktree.as_ref().is_some_and(|path| path.is_dir()) {
                    return Err(not_resumed("its worktree is gone"));
                }
            }
            None => return Err(not_resumed("the thread isolation is unknown")),
        }
        let session_id = record.session_id.as_deref().unwrap_or_default();
        let has_session = self
            .cli_homes
            .get(definition.cli)
            .is_some_and(|home| adapter::has_session(definition.cli, session_id, home));
        if !has_session {
            return Err(not_resumed("the CLI session has no transcript"));
        }
        Ok(definition)
    }

    /// `thread resume` of the interrupted direct conversation `record`: its
    /// CLI resumes its session, with the whole definition of the agent and
    /// a new credential, in a new focused pane of the layout. The error is
    /// `(code, message)`.
    fn resume_direct_conversation(
        &mut self,
        ws_idx: usize,
        state_dir: &Path,
        record: ThreadRecord,
    ) -> Result<(), (&'static str, String)> {
        let agents = agents::list(state_dir);
        let definition = self.resumable_definition(&record, &agents).map_err(
            |(Refusal::Running(body) | Refusal::Ended(body) | Refusal::NoThread(body))| {
                ("thread_not_resumed", body)
            },
        )?;
        let registry = threads::registry(state_dir);
        let thread_id = record.id.clone();
        let session_id = record.session_id.clone().unwrap_or_default();
        let cwd = thread_cwd(
            state_dir,
            &self.state.worktree_directory,
            &self.workspace_stable_id(ws_idx),
            &record,
        )
        .map_err(|reason| ("thread_not_resumed", reason))?;
        write_agy_role(definition, &cwd).map_err(|reason| ("thread_not_resumed", reason))?;
        let argv = adapter::resume_argv(definition, "", &session_id);
        record_state(&registry, &thread_id, ThreadState::Active, None);
        self.start_thread(ws_idx, state_dir, record.clone(), cwd, &argv, true)
            .map_err(|reason| {
                // It stays interrupted: the next `thread resume` can go.
                record_state(
                    &registry,
                    &thread_id,
                    ThreadState::Interrupted,
                    record.end_reason.as_deref(),
                );
                self.refresh_folder_threads();
                ("thread_not_resumed", reason)
            })?;
        Ok(())
    }

    /// Opens a direct conversation with the agent `name` (#26): a thread
    /// outside every channel whose CLI runs, with the whole definition of the
    /// agent and no prompt, in a new focused pane of the layout. It takes no
    /// slot and skips the queue. The result is the thread ID; the error is
    /// `(code, message)`.
    pub(crate) fn open_direct_conversation(
        &mut self,
        ws_idx: usize,
        state_dir: &Path,
        name: &str,
    ) -> Result<String, (&'static str, String)> {
        let agents = agents::list(state_dir);
        let definition = agents
            .iter()
            .find(|definition| definition.name == name)
            .ok_or_else(|| {
                (
                    "agent_not_found",
                    format!("@{name} is not an agent of the workspace"),
                )
            })?;
        let registry = threads::registry(state_dir);
        let thread = registry
            .create(
                NewThread {
                    agent: definition.name.clone(),
                    cli: definition.cli,
                    origin: ThreadOrigin::Direct,
                    channel: None,
                    origin_message_id: None,
                    opener_thread_id: None,
                    depth: 1,
                    isolation: definition.isolation,
                    session_id: adapter::new_session_id(definition.cli),
                },
                time::OffsetDateTime::now_utc(),
            )
            .map_err(|err| (err.code(), err.to_string()))?;
        let thread_id = thread.id.clone();
        let session_id = thread.session_id.clone().unwrap_or_default();
        let workspace_stable_id = self.workspace_stable_id(ws_idx);
        let started = thread_cwd(
            state_dir,
            &self.state.worktree_directory,
            &workspace_stable_id,
            &thread,
        )
        .and_then(|cwd| {
            write_agy_role(definition, &cwd)?;
            let argv = adapter::launch_argv(definition, "", &session_id);
            self.start_thread(ws_idx, state_dir, thread, cwd, &argv, true)
        });
        match started {
            Ok(_) => Ok(thread_id),
            Err(reason) => {
                record_state(&registry, &thread_id, ThreadState::Failed, Some(&reason));
                self.refresh_folder_threads();
                Err((
                    "thread_not_started",
                    format!("the direct conversation with @{name} did not start: {reason}"),
                ))
            }
        }
    }

    /// The stable ID of the folder of the workspace at `ws_idx`, from
    /// `workspace.toml`.
    fn workspace_stable_id(&self, ws_idx: usize) -> String {
        self.state.workspaces[ws_idx]
            .folder
            .as_ref()
            .map(|binding| binding.id.clone())
            .unwrap_or_default()
    }

    /// Starts `argv` in a new focused pane of the layout of the workspace,
    /// to the right of its focused pane, with agent detection.
    fn spawn_layout_pane(
        &mut self,
        ws_idx: usize,
        cwd: PathBuf,
        argv: &[String],
        extra_env: Vec<(String, String)>,
        title: Option<String>,
    ) -> std::io::Result<(PaneId, TerminalId)> {
        let target = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|workspace| workspace.focused_pane_id())
            .ok_or_else(|| std::io::Error::other("the workspace has no pane"))?;
        let direction = ratatui::layout::Direction::Horizontal;
        let (rows, cols) = self
            .state
            .new_pane_size(crate::ui::NewPanePlacement::Split {
                ws_idx,
                target,
                direction,
                ratio: 0.5,
            });
        let scrollback_limit_bytes = self.state.pane_scrollback_limit_bytes;
        let host_terminal_theme = self.state.host_terminal_theme;
        let host_terminal_appearance = self.pane_host_terminal_appearance();
        let (tab_index, mut new_pane) = self.state.workspaces[ws_idx]
            .split_pane_argv_command(
                target,
                direction,
                rows,
                cols,
                Some(cwd),
                argv,
                extra_env,
                scrollback_limit_bytes,
                host_terminal_theme,
                host_terminal_appearance,
                true,
                crate::pane::AgentDetection::Enabled,
            )
            .ok_or_else(|| std::io::Error::other("the focused pane disappeared"))??;
        if let Some(title) = title {
            new_pane.terminal.set_manual_label(title);
        }
        let (pane_id, terminal_id) = (new_pane.pane_id, new_pane.terminal.id.clone());
        self.adopt_split_pane(ws_idx, tab_index, new_pane);
        self.state.focus_pane_in_workspace(ws_idx, pane_id);
        self.state.mode = crate::app::Mode::Terminal;
        Ok((pane_id, terminal_id))
    }

    /// Starts `argv` in a new background pane of the workspace: a pane with
    /// agent detection and a pane identity, in no tab.
    fn spawn_background_pane(
        &mut self,
        ws_idx: usize,
        cwd: PathBuf,
        argv: &[String],
        extra_env: Vec<(String, String)>,
        title: Option<String>,
    ) -> std::io::Result<(PaneId, TerminalId)> {
        let workspace = self
            .state
            .workspaces
            .get_mut(ws_idx)
            .ok_or_else(|| std::io::Error::other("the workspace disappeared"))?;
        let reserved = workspace.reserve_background_pane_number();
        let launch_env = PaneLaunchEnv::from_extra(extra_env)
            .with_background_identity(workspace.id.clone(), reserved.public_id.clone());
        let pane_id = PaneId::alloc();
        let terminal_id = TerminalId::alloc();
        let (cols, rows) = self.state.headless_size;
        let runtime = TerminalRuntime::spawn_argv_command(
            pane_id,
            rows.max(4),
            cols.max(4),
            cwd.clone(),
            argv,
            &launch_env,
            crate::pane::AgentDetection::Enabled,
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            self.pane_host_terminal_appearance(),
            self.event_tx.clone(),
            self.render_notify.clone(),
            self.render_dirty.clone(),
        )?;
        self.terminal_runtimes.insert(terminal_id.clone(), runtime);
        let mut terminal =
            TerminalState::new(terminal_id.clone(), cwd).with_launch_argv(argv.to_vec());
        terminal.manual_label = title;
        self.state.terminals.insert(terminal_id.clone(), terminal);
        self.state.workspaces[ws_idx].insert_background_pane(
            reserved,
            pane_id,
            PaneState::new(terminal_id.clone()),
        );
        Ok((pane_id, terminal_id))
    }

    /// Advances the running threads whose agent state changed. A thread whose
    /// agent finished its turn is done; a thread whose agent began to wait
    /// for an approval says so in its channel.
    pub(crate) fn observe_thread_states(&mut self, updates: &[PaneStateUpdate]) {
        if self.running_threads.is_empty() {
            return;
        }
        self.record_reported_sessions();
        for update in updates {
            let Some(thread) = self.running_threads.get_mut(&update.pane_id) else {
                continue;
            };
            // The thread index shows the agent state of a hidden pane.
            self.render_dirty.request_generic();
            match thread.progress.observe(update.state) {
                ThreadStep::Running => {}
                ThreadStep::Blocked => {
                    let Some(channel) = thread.channel.clone() else {
                        continue;
                    };
                    let state_dir = thread.state_dir.clone();
                    let thread_id = thread.thread_id.clone();
                    let body = format!("@{} precisa de aprovação", thread.agent);
                    self.post_system_message(
                        Some(update.ws_idx),
                        &state_dir,
                        &channel,
                        Some(&thread_id),
                        body,
                    );
                }
                // You go on talking to the CLI of a direct conversation.
                ThreadStep::Done if thread.direct => {}
                ThreadStep::Done => {
                    if !self.pending_mention_at_idle(update.pane_id) {
                        self.end_thread(update.pane_id, ThreadState::Done, None);
                    }
                }
            }
        }
    }

    /// Records the session that the herdr integration of the CLI reported
    /// from the pane of a running thread without a session ID (codex, agy),
    /// so the thread can resume it. Only those threads are read.
    fn record_reported_sessions(&mut self) {
        let terminals = &self.state.terminals;
        for thread in self.running_threads.values_mut() {
            let (None, Some(cli)) = (&thread.session_id, thread.cli) else {
                continue;
            };
            let Some(session) = terminals
                .get(&thread.terminal_id)
                .and_then(|terminal| terminal.persisted_agent_session.as_ref())
                .filter(|session| {
                    session.agent == cli.as_str()
                        && session.session_ref.kind == crate::agent_resume::AgentSessionRefKind::Id
                        && adapter::is_plain_session_id(&session.session_ref.value)
                })
            else {
                continue;
            };
            let session_id = session.session_ref.value.clone();
            match threads::registry(&thread.state_dir)
                .record_session(&thread.thread_id, &session_id)
            {
                Ok(()) => thread.session_id = Some(session_id),
                Err(err) => {
                    tracing::warn!(thread = %thread.thread_id, %err, "cannot record the thread session");
                }
            }
        }
    }

    /// Posts `body` as a system message of the channel `channel_name` and
    /// announces it. A post that fails is logged.
    pub(crate) fn post_system_message(
        &mut self,
        ws_idx: Option<usize>,
        state_dir: &Path,
        channel_name: &str,
        thread_id: Option<&str>,
        body: String,
    ) {
        let posted = channel::open(state_dir, channel_name).and_then(|channel| {
            channel.post_system(
                body,
                thread_id.map(str::to_owned),
                time::OffsetDateTime::now_utc(),
            )
        });
        match (posted, ws_idx) {
            (Ok(message), Some(ws_idx)) => {
                self.announce_channel_message(ws_idx, message);
            }
            (Ok(_), None) => {}
            (Err(err), _) => {
                tracing::warn!(channel = %channel_name, %err, "cannot post a system message");
            }
        }
    }

    /// Runs the wiki lint (#29). With problems, it posts the report in
    /// `channel_name` as a system message that mentions the Chief of Staff,
    /// and that mention opens a thread of the Chief of Staff. A report from
    /// `origin_thread_id` is a post of its delegation chain, so a chain of
    /// reports stops at `max_delegation_depth` (#18). The result is the
    /// problems and the ID of the report.
    pub(crate) fn lint_wiki(
        &mut self,
        state_dir: &Path,
        channel_name: &str,
        origin_thread_id: Option<&str>,
    ) -> Result<(Vec<WikiLintProblem>, Option<u64>), String> {
        let problems = wiki::lint(&state_dir.join("wiki")).map_err(|err| err.to_string())?;
        if problems.is_empty() {
            return Ok((problems, None));
        }
        let agents = agents::list(state_dir);
        let chief = agents
            .iter()
            .find(|agent| agent.reserved)
            .map_or("chief", |agent| agent.name.as_str());
        let body = wiki::lint_report(chief, &problems);
        let mentions =
            crate::regents::mention::resolve(&body, agents.iter().map(|agent| agent.name.as_str()));
        let message = channel::open(state_dir, channel_name)
            .and_then(|channel| {
                channel.post(
                    NewMessage {
                        author: Author::system(),
                        body,
                        reply_to: None,
                        origin_thread_id: origin_thread_id.map(str::to_owned),
                        mentions,
                    },
                    time::OffsetDateTime::now_utc(),
                )
            })
            .map_err(|err| err.to_string())?;
        let id = message.id;
        if let Some(ws_idx) = self.folder_workspace_index(state_dir) {
            self.announce_channel_message(ws_idx, message.clone());
            self.open_mention_threads(ws_idx, state_dir, &message, &agents, None);
        }
        Ok((problems, Some(id)))
    }

    /// Handles the exit of a background pane process. True when the pane was
    /// a thread: a running thread ends, and the exit of an ended thread is
    /// expected.
    pub(crate) fn end_exited_thread(&mut self, pane_id: PaneId) -> bool {
        if self.expected_thread_exits.remove(&pane_id) {
            return true;
        }
        let Some(thread) = self.running_threads.get(&pane_id) else {
            return false;
        };
        if thread.direct {
            // herdr handles the exit of a pane of the layout.
            self.end_thread(pane_id, ThreadState::Done, None);
            return false;
        }
        let (state, reason) = thread.progress.state_after_exit();
        self.end_thread(pane_id, state, reason);
        // The process already exited: no other exit event follows.
        self.expected_thread_exits.remove(&pane_id);
        true
    }

    /// `pane.close` on a background thread pane: the thread ends as failed.
    /// False when the pane is not one; the pane of a direct conversation or
    /// of a pinned thread closes as a pane of the layout.
    pub(crate) fn close_thread_pane(&mut self, pane_id: PaneId) -> bool {
        if self
            .running_threads
            .get(&pane_id)
            .is_none_or(RunningThread::in_layout)
        {
            return false;
        }
        self.end_thread(pane_id, ThreadState::Failed, Some(PANE_CLOSED));
        true
    }

    /// Ends the threads whose terminals are about to stop because their pane
    /// or workspace closed. Call it before the runtimes shut down.
    pub(crate) fn end_threads_of_detached_terminals(&mut self, terminal_ids: &[TerminalId]) {
        if self.running_threads.is_empty() || terminal_ids.is_empty() {
            return;
        }
        let ended: Vec<(PaneId, bool)> = self
            .running_threads
            .iter()
            .filter(|(_, thread)| terminal_ids.contains(&thread.terminal_id))
            .map(|(&pane_id, thread)| (pane_id, thread.direct))
            .collect();
        for (pane_id, direct) in ended {
            // Closing its pane is how a direct conversation ends.
            if direct {
                self.end_thread(pane_id, ThreadState::Done, None);
            } else {
                self.end_thread(pane_id, ThreadState::Failed, Some(PANE_CLOSED));
            }
        }
    }

    /// Marks every running thread interrupted, for a live handoff that does
    /// not carry thread panes (#19). Their runtimes stop with the old server.
    pub(crate) fn interrupt_running_threads(&mut self) {
        for (_, thread) in std::mem::take(&mut self.running_threads) {
            self.interrupt_thread(
                &thread.state_dir,
                &thread.thread_id,
                &thread.agent,
                thread.channel.as_deref(),
                SERVER_HANDOFF,
            );
        }
        self.refresh_folder_threads();
    }

    /// Marks the threads that run in a pane of the layout interrupted before
    /// a live handoff, which does not carry them: direct conversations (#26)
    /// and pinned threads (#27). The result is their panes, each with true for
    /// a pinned thread, where the caller stops the CLI so the new server shows
    /// no CLI of an interrupted thread.
    pub(crate) fn interrupt_layout_threads(&mut self) -> Vec<(PaneId, bool)> {
        let panes: Vec<(PaneId, bool)> = self
            .running_threads
            .iter()
            .filter(|(_, thread)| thread.in_layout())
            .map(|(&pane_id, thread)| (pane_id, thread.pinned))
            .collect();
        for (pane_id, _) in &panes {
            if let Some(thread) = self.running_threads.remove(pane_id) {
                self.interrupt_thread(
                    &thread.state_dir,
                    &thread.thread_id,
                    &thread.agent,
                    thread.channel.as_deref(),
                    SERVER_HANDOFF,
                );
            }
        }
        self.refresh_folder_threads();
        panes
    }

    /// Keeps the panes of the threads that run in the layout out of the
    /// agent restore of herdr: without the role and the credential of the
    /// thread, a restart brings such a pane back as a shell, and `thread
    /// resume` is the way back to the thread (#19, #26). The pane of a pinned
    /// thread keeps its label, so the restored pane shows which thread was
    /// pinned there (#27).
    pub(crate) fn forget_layout_thread_clis_in_snapshot(
        &self,
        snapshot: &mut crate::persist::SessionSnapshot,
    ) {
        let panes = snapshot
            .workspaces
            .iter_mut()
            .flat_map(|workspace| &mut workspace.tabs)
            .flat_map(|tab| &mut tab.panes);
        for (raw, pane) in panes {
            let Some(thread) = self
                .running_threads
                .get(&PaneId::from_raw(*raw))
                .filter(|thread| thread.in_layout())
            else {
                continue;
            };
            if thread.direct {
                pane.label = None;
            }
            pane.agent_session = None;
            pane.agent_resume = None;
            pane.launch_argv = None;
        }
    }

    /// Records the final state, removes the background pane or the pane of
    /// a pinned thread and stops its CLI process. The CLI session stays in
    /// the registry.
    fn end_thread(&mut self, pane_id: PaneId, state: ThreadState, reason: Option<&str>) {
        let Some(thread) = self.running_threads.remove(&pane_id) else {
            return;
        };
        // ADR-0004: a failed or interrupted turn can be incomplete or go on.
        if state == ThreadState::Done && !thread.decision_turn {
            self.capture_reply(pane_id, &thread);
        }
        if let Some(runtime) = self.terminal_runtimes.get(&thread.terminal_id) {
            let output = runtime.recent_ansi_snapshot(OUTPUT_LINES).text;
            if let Err(err) = threads::write_output(&thread.state_dir, &thread.thread_id, &output) {
                tracing::warn!(thread = %thread.thread_id, %err, "cannot record the thread output");
            }
        }
        if self
            .state
            .popup_pane
            .as_ref()
            .is_some_and(|popup| popup.thread && popup.pane_id == pane_id)
        {
            self.close_popup_pane();
        }
        record_state(
            &threads::registry(&thread.state_dir),
            &thread.thread_id,
            state,
            reason,
        );
        if let (ThreadState::Failed, Some(reason), Some(channel)) = (state, reason, &thread.channel)
        {
            let ws_idx = self.find_pane(pane_id).map(|(ws_idx, _)| ws_idx);
            self.post_system_message(
                ws_idx,
                &thread.state_dir,
                channel,
                Some(&thread.thread_id),
                format!("a thread de @{} falhou: {reason}", thread.agent),
            );
        }
        self.refresh_folder_threads();
        // herdr closes the pane of a direct conversation, a pane of the layout.
        // The pane of a pinned thread closes with the thread, as a background
        // pane does; when herdr already closed it, nothing is left to do.
        if thread.pinned {
            self.release_thread_layout_pane(pane_id, false);
        } else if !thread.direct {
            for workspace in &mut self.state.workspaces {
                workspace.remove_background_pane(pane_id);
            }
            self.state.terminals.remove(&thread.terminal_id);
            self.state.pending_agent_notifications.remove(&pane_id);
            if self.terminal_runtimes.get(&thread.terminal_id).is_some() {
                self.expected_thread_exits.insert(pane_id);
                self.shutdown_terminal_runtime(thread.terminal_id);
            }
        }
        self.end_pending_mention(&thread.state_dir, &thread.thread_id);
        let wiki_now = thread
            .wiki_before
            .map(|before| (before, wiki::fingerprint(&thread.state_dir.join("wiki"))));
        if let Some((before, now)) = wiki_now.filter(|(before, now)| before != now) {
            // Another running channel thread of the Chief of Staff lints at its
            // end, so the change gives one report and not two. A direct
            // conversation stays open until its pane closes (or ends in a
            // handoff without linting), so never defer a lint to one.
            if let Some(other) = self.running_threads.values_mut().find(|other| {
                !other.direct && other.state_dir == thread.state_dir && other.wiki_before.is_some()
            }) {
                other.wiki_before = Some(before);
            } else {
                // A thread without a channel (a direct conversation) reports in `#geral`.
                let channel = thread.channel.as_deref().unwrap_or(LINT_CHANNEL);
                match self.lint_wiki(&thread.state_dir, channel, Some(&thread.thread_id)) {
                    Ok(_) => {
                        // Any open direct conversation with the Chief of Staff saw
                        // the wiki before this change; advance its baseline so
                        // closing its pane later does not repeat a lint already run.
                        for other in self.running_threads.values_mut() {
                            if other.direct
                                && other.state_dir == thread.state_dir
                                && other.wiki_before.is_some()
                            {
                                other.wiki_before = Some(now);
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(thread = %thread.thread_id, %err, "cannot lint the wiki");
                    }
                }
            }
        }
        // The slot is free.
        self.drain_thread_queue(&thread.state_dir);
    }

    /// Posts the last reply of a done thread turn in its channel as its
    /// agent, when the thread did not post after the turn started: from the
    /// CLI transcript, or from the screen when the session has no
    /// transcript. Mentions in the reply open no thread; to delegate, the
    /// agent posts.
    fn capture_reply(&mut self, pane_id: PaneId, thread: &RunningThread) {
        let (Some(channel_name), Some(after)) = (&thread.channel, thread.turn_message_id) else {
            return;
        };
        let transcript_reply = match (thread.cli, &thread.session_id) {
            (Some(cli), Some(session_id)) => self
                .cli_homes
                .get(cli)
                .and_then(|home| adapter::last_reply(cli, session_id, home)),
            _ => None,
        };
        if let Some(reply) = transcript_reply
            .as_ref()
            .filter(|reply| reply.turn < thread.turn)
        {
            // The last turn of the transcript is an earlier turn: its reply
            // is already in the channel.
            tracing::info!(thread = %thread.thread_id, turn = thread.turn,
                transcript_turn = reply.turn, "the transcript has no reply of the thread turn");
            return;
        }
        let reply = transcript_reply.or_else(|| {
            let runtime = self.terminal_runtimes.get(&thread.terminal_id)?;
            let screen = runtime.recent_unwrapped_text_snapshot(OUTPUT_LINES).text;
            // Every turn prompt ends with the same line, so the screen reply
            // is the one of the last turn; the registry names the turn.
            Some(adapter::TurnReply {
                turn: thread.turn,
                text: adapter::screen_reply(&screen),
            })
        });
        let Some(reply) = reply else {
            return;
        };
        let Some(body) = reply.text else {
            tracing::info!(thread = %thread.thread_id, turn = reply.turn,
                "the thread turn has no text reply to capture");
            return;
        };
        let capture = Capture {
            agent: thread.agent.clone(),
            thread_id: thread.thread_id.clone(),
            turn: reply.turn,
            after,
            body,
        };
        let posted = channel::open(&thread.state_dir, channel_name)
            .and_then(|channel| channel.post_capture(capture, time::OffsetDateTime::now_utc()));
        match posted {
            Ok(Some(message)) => {
                tracing::info!(thread = %thread.thread_id, turn = reply.turn,
                    message = message.id, "captured the reply of a thread that did not post");
                if let Some((ws_idx, _)) = self.find_pane(pane_id) {
                    self.announce_channel_message(ws_idx, message);
                }
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(thread = %thread.thread_id, %err, "cannot capture the thread reply");
            }
        }
    }

    /// Agent of the running thread `thread_id` of the workspace whose state
    /// directory is `state_dir`, when `token` is its credential.
    pub(crate) fn thread_agent(
        &self,
        state_dir: &Path,
        thread_id: &str,
        token: &str,
    ) -> Option<&str> {
        self.running_threads
            .values()
            .find(|thread| {
                thread.thread_id == thread_id
                    && thread.state_dir == state_dir
                    && thread.token == token
            })
            .map(|thread| thread.agent.as_str())
    }

    /// Public pane ID of the running thread `thread_id` of the workspace
    /// whose state directory is `state_dir`.
    pub(crate) fn running_thread_pane_id(
        &self,
        state_dir: &Path,
        thread_id: &str,
    ) -> Option<String> {
        let (pane_id, _) = self
            .running_threads
            .iter()
            .find(|(_, thread)| thread.thread_id == thread_id && thread.state_dir == state_dir)?;
        let (ws_idx, _) = self.find_pane(*pane_id)?;
        self.public_pane_id(ws_idx, *pane_id)
    }
}

/// Why `thread.open` cannot show a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThreadPopupError {
    /// Another popup is open; a thread popup only replaces a thread popup.
    PopupOpen,
    NotFound,
    /// The thread is not running and recorded no output.
    NoOutput,
    CannotStart,
}

impl App {
    /// Lists the thread registry of each connected open folder workspace
    /// again. It reads one database per folder workspace: call it after a
    /// registry write and with the folder checks, never from render.
    pub(crate) fn refresh_folder_threads(&mut self) {
        let records: std::collections::HashMap<String, Vec<threads::ThreadRecord>> = self
            .state
            .workspaces
            .iter()
            .filter_map(|workspace| workspace.folder.as_ref())
            .filter(|binding| !self.disconnected_folders.contains(&binding.id))
            .map(|binding| {
                let state_dir = binding.root.join(crate::regents::folder::STATE_DIR);
                let list = threads::registry(&state_dir)
                    .recent(INDEX_THREADS)
                    .unwrap_or_else(|err| {
                        tracing::warn!(%err, "cannot list the threads of a workspace");
                        Vec::new()
                    });
                (binding.id.clone(), list)
            })
            .collect();
        if records != self.folder_threads {
            self.folder_threads = records;
            self.render_dirty.request_generic();
        }
    }

    /// The `INDEX_THREADS` newest threads of the workspace at `index`, newest
    /// first, as of the last refresh. It reads no file, so snapshot code can
    /// call it.
    pub(crate) fn workspace_thread_records(&self, index: usize) -> &[threads::ThreadRecord] {
        self.state
            .workspaces
            .get(index)
            .and_then(|workspace| workspace.folder.as_ref())
            .and_then(|binding| self.folder_threads.get(&binding.id))
            .map_or(&[], Vec::as_slice)
    }

    /// Detected agent state of the running thread `thread_id` of the
    /// workspace whose state directory is `state_dir`.
    pub(crate) fn running_thread_agent_state(
        &self,
        state_dir: &Path,
        thread_id: &str,
    ) -> Option<crate::detect::AgentState> {
        let thread = self
            .running_threads
            .values()
            .find(|thread| thread.thread_id == thread_id && thread.state_dir == state_dir)?;
        self.state
            .terminals
            .get(&thread.terminal_id)
            .map(|terminal| terminal.state)
    }

    /// True when the open popup shows a thread: the pane of a running thread
    /// or the output of an ended one. A click outside closes it, and another
    /// thread replaces it.
    pub(crate) fn popup_shows_thread(&self) -> bool {
        self.state.popup_pane.as_ref().is_some_and(|popup| {
            popup.thread
                || self
                    .state
                    .terminals
                    .get(&popup.terminal_id)
                    .and_then(|terminal| terminal.launch_argv.as_deref())
                    .is_some_and(|argv| {
                        matches!(argv, [_, group, command, _]
                            if group == "thread"
                                && command == crate::cli::thread_bindings::OUTPUT_COMMAND)
                    })
        })
    }

    /// The running thread that the open popup shows, for the pin action of
    /// the popup.
    pub(crate) fn popup_thread(&self) -> Option<crate::api::schema::ThreadOpenParams> {
        let popup = self
            .state
            .popup_pane
            .as_ref()
            .filter(|popup| popup.thread)?;
        let thread = self.running_threads.get(&popup.pane_id)?;
        let (ws_idx, _) = self.find_pane(popup.pane_id)?;
        Some(crate::api::schema::ThreadOpenParams {
            workspace_id: Some(self.public_workspace_id(ws_idx)),
            thread_id: thread.thread_id.clone(),
        })
    }

    /// Shows the thread `thread_id` as a popup over the layout: the pane of a
    /// running thread, or the recorded output of an ended one, read only.
    /// Closing the popup of a running thread keeps the thread.
    pub(crate) fn open_thread_popup(
        &mut self,
        state_dir: &Path,
        thread_id: &str,
    ) -> Result<(), ThreadPopupError> {
        if self.state.popup_pane.is_some() {
            if !self.popup_shows_thread() {
                return Err(ThreadPopupError::PopupOpen);
            }
            self.close_popup_pane();
        }
        let running = self
            .running_threads
            .iter()
            .find(|(_, thread)| thread.thread_id == thread_id && thread.state_dir == state_dir)
            .map(|(&pane_id, thread)| (pane_id, thread.terminal_id.clone(), thread.in_layout()));
        if let Some((pane_id, _, true)) = running {
            // A direct conversation or a pinned thread is already a pane of
            // the layout.
            self.focus_layout_pane(pane_id);
            return Ok(());
        }
        if let Some((pane_id, terminal_id, _)) = running {
            self.state.popup_pane = Some(crate::app::state::PopupPaneState {
                pane_id,
                terminal_id,
                width: None,
                height: None,
                thread: true,
            });
            self.state.mode = crate::app::Mode::Terminal;
            self.render_dirty.request_generic();
            self.render_notify.notify_one();
            return Ok(());
        }
        if !threads::has_output(state_dir, thread_id) {
            let known = threads::registry(state_dir)
                .list()
                .is_ok_and(|records| records.iter().any(|record| record.id == thread_id));
            return Err(if known {
                ThreadPopupError::NoOutput
            } else {
                ThreadPopupError::NotFound
            });
        }
        let argv = output_argv(thread_id).map_err(|_| ThreadPopupError::CannotStart)?;
        let folder = state_dir.parent().unwrap_or(state_dir).to_path_buf();
        self.spawn_popup_argv_command(
            &argv,
            Some(folder),
            Vec::new(),
            crate::app::popup::PopupGeometry::default(),
        )
        .map_err(|err| {
            tracing::warn!(thread = %thread_id, %err, "cannot open the thread output popup");
            ThreadPopupError::CannotStart
        })
    }
}

impl App {
    /// Pins the running thread `thread_id` (#27): its background pane moves,
    /// with its process, into the layout of its workspace, to the right of
    /// the focused pane, and takes the focus. The popup of the thread
    /// closes. The thread stays the same: it keeps its slot and its state,
    /// and when it ends, its pane closes. A thread that already runs in the
    /// layout only takes the focus. The error is `(code, message)`.
    pub(crate) fn pin_thread(
        &mut self,
        state_dir: &Path,
        thread_id: &str,
    ) -> Result<(), (&'static str, String)> {
        let Some((&pane_id, thread)) = self
            .running_threads
            .iter()
            .find(|(_, thread)| thread.thread_id == thread_id && thread.state_dir == state_dir)
        else {
            return Err((
                "thread_not_running",
                format!("thread {thread_id} does not run; only a running thread can be pinned"),
            ));
        };
        if !thread.in_layout() {
            let (ws_idx, tab_idx) =
                self.move_background_pane_into_layout(pane_id)
                    .ok_or_else(|| {
                        (
                            "thread_not_pinned",
                            format!("the pane of thread {thread_id} cannot move into the layout"),
                        )
                    })?;
            if let Some(thread) = self.running_threads.get_mut(&pane_id) {
                thread.pinned = true;
            }
            if self
                .state
                .popup_pane
                .as_ref()
                .is_some_and(|popup| popup.thread && popup.pane_id == pane_id)
            {
                self.close_popup_pane();
            }
            self.schedule_session_save();
            self.emit_layout_updated_event(ws_idx, tab_idx);
        }
        self.focus_layout_pane(pane_id);
        Ok(())
    }

    /// Moves the background pane `pane_id` into the active tab of its
    /// workspace, to the right of the focused pane. Its terminal and its
    /// process do not change. The result is its workspace and tab.
    fn move_background_pane_into_layout(&mut self, pane_id: PaneId) -> Option<(usize, usize)> {
        let (ws_idx, _) = self.find_pane(pane_id)?;
        let workspace = &mut self.state.workspaces[ws_idx];
        let target = workspace.focused_pane_id()?;
        let tab_idx = workspace.find_tab_index_for_pane(target)?;
        // Not `remove_background_pane`: the pane keeps its public ID.
        let pane_state = workspace.background_panes.remove(&pane_id)?;
        let moved = crate::workspace::MovedPane {
            pane_id,
            pane_state,
        };
        let direction = ratatui::layout::Direction::Horizontal;
        match workspace.insert_moved_pane_into_tab(tab_idx, target, moved, direction, 0.5, true) {
            Ok(_) => Some((ws_idx, tab_idx)),
            Err(moved) => {
                workspace.background_panes.insert(pane_id, moved.pane_state);
                None
            }
        }
    }

    /// Gives the focus to the pane of the layout `pane_id`.
    fn focus_layout_pane(&mut self, pane_id: PaneId) {
        if let Some((ws_idx, _)) = self.find_pane(pane_id) {
            self.state.focus_pane_in_workspace(ws_idx, pane_id);
            self.state.mode = crate::app::Mode::Terminal;
            self.render_dirty.request_generic();
            self.render_notify.notify_one();
        }
    }
}

/// Command line of the popup of an ended thread: the running binary's
/// `thread output` command, in the workspace folder.
fn output_argv(thread_id: &str) -> std::io::Result<Vec<String>> {
    // Unit tests run in the test binary, which must not start itself again.
    #[cfg(test)]
    let program = std::path::PathBuf::from(if cfg!(windows) {
        "C:\\Windows\\System32\\whoami.exe"
    } else {
        "/usr/bin/true"
    });
    #[cfg(not(test))]
    let program = crate::platform::launch_executable()?;
    Ok(vec![
        program.display().to_string(),
        "thread".into(),
        crate::cli::thread_bindings::OUTPUT_COMMAND.into(),
        thread_id.into(),
    ])
}

/// Why a threaded reply did not resume its thread: the system message to
/// post.
#[derive(Debug)]
enum Refusal {
    /// The thread runs or waits; it reads the reply in the channel.
    Running(String),
    /// The thread cannot continue; a mention opens a new thread.
    Ended(String),
    /// The registry has no such thread.
    NoThread(String),
}

fn still_running(agent: &str, thread_id: &str) -> String {
    format!("@{agent} ainda está na thread {thread_id}; a resposta fica no canal")
}

/// The prompt of the resume of `thread` by `reply`: the messages after the
/// message that started the previous turn, without the posts of the thread,
/// at most `adapter::RECENT_MESSAGES`.
fn resume_prompt(
    channel: &Channel,
    reply: &Message,
    thread: &threads::ThreadRecord,
    worktree_wiki: Option<&Path>,
) -> String {
    let previous = thread.turn_message_id.unwrap_or(0);
    let new: Vec<Message> = match channel.read(ReadRange {
        before: Some(reply.id.saturating_add(1)),
        limit: Some(adapter::RECENT_MESSAGES),
    }) {
        Ok(recent) => recent
            .into_iter()
            .filter(|message| {
                message.id > previous
                    && message.origin_thread_id.as_deref() != Some(thread.id.as_str())
            })
            .collect(),
        Err(err) => {
            tracing::warn!(%err, "cannot read the channel for a resume prompt");
            vec![reply.clone()]
        }
    };
    adapter::resume_prompt(reply, &new, worktree_wiki)
}

/// The opener and the depth of a thread that a mention in a post of
/// `origin_thread_id` opens: no opener and depth 1 for a human post. The
/// error is the system message of a chain past `max_delegation_depth`.
fn delegation(
    state_dir: &Path,
    origin_thread_id: Option<&str>,
) -> Result<(Option<String>, u32), String> {
    let Some(opener_id) = origin_thread_id else {
        return Ok((None, 1));
    };
    let root = state_dir.parent().unwrap_or(state_dir);
    let max = crate::regents::folder::read_manifest(root)
        .map(|manifest| manifest.max_delegation_depth)
        .map_err(|err| format!("a menção de {opener_id} não abriu thread: {err}"))?;
    let opener = threads::registry(state_dir)
        .get(opener_id)
        .map_err(|err| format!("a menção de {opener_id} não abriu thread: {err}"))?;
    let depth = threads::delegation_depth(opener.as_ref().map(|record| record.depth), max)
        .map_err(|depth| {
            format!(
                "a menção de {opener_id} não abriu thread: a cadeia de delegação chegaria à \
                 profundidade {depth}, e o máximo deste workspace é {max} \
                 (max_delegation_depth)"
            )
        })?;
    Ok((opener.map(|record| record.id), depth))
}

/// The message `id` of `channel`.
fn read_message(channel: &Channel, id: u64) -> Option<Message> {
    channel
        .read(ReadRange {
            before: Some(id.saturating_add(1)),
            limit: Some(1),
        })
        .inspect_err(|err| tracing::warn!(%err, "cannot read a channel message"))
        .ok()?
        .pop()
        .filter(|message| message.id == id)
}

/// Where the turn of `thread` runs: the workspace folder, or the git
/// worktree of a worktree thread. The first turn creates the worktree, on a
/// new branch `regents/<short workspace ID>/<agent>-<thread>` from the HEAD
/// of the folder, under `worktrees` (the herdr worktree directory), and
/// records it; a later turn runs in the same one.
/// The worktree stays after the thread ends.
fn thread_cwd(
    state_dir: &Path,
    worktrees: &Path,
    workspace_id: &str,
    thread: &ThreadRecord,
) -> Result<PathBuf, String> {
    let folder = state_dir.parent().unwrap_or(state_dir);
    if thread.isolation != Some(Isolation::Worktree) {
        return Ok(folder.to_path_buf());
    }
    if let Some(worktree) = &thread.worktree {
        return if worktree.is_dir() {
            Ok(worktree.clone())
        } else {
            Err(format!("its worktree {} is gone", worktree.display()))
        };
    }
    let repo = crate::workspace::git_space_metadata(folder).ok_or(
        "the agent runs in a git worktree, and the workspace folder is not a git repository",
    )?;
    // The workspace ID keeps apart repositories with the same name, and
    // workspaces in subfolders of one repository, whose thread IDs repeat.
    let short_id = workspace_id.get(..8).unwrap_or(workspace_id);
    let branch = format!("regents/{short_id}/{}-{}", thread.agent, thread.id);
    let space = format!("{}-{short_id}", repo.repo_name);
    let checkout = crate::worktree::default_checkout_path(worktrees, &space, &branch);
    if let Some(parent) = checkout.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
    }
    // shortcut: git runs on the server loop; move it to a worker, as
    // `worktree.create` does, when a large checkout stalls the server.
    // Always a new branch: an existing one holds the work of another thread.
    let add = crate::worktree::build_worktree_add_new_branch_command(
        &repo.repo_root,
        &checkout,
        &branch,
        "HEAD",
        false,
    );
    crate::worktree::run_worktree_command(&add)
        .map_err(|err| format!("cannot create its git worktree: {err}"))?;
    // A workspace in a subfolder of the repository runs in that subfolder.
    let cwd = match folder.strip_prefix(&repo.repo_root) {
        Ok(subfolder) if !subfolder.as_os_str().is_empty() => checkout.join(subfolder),
        _ => checkout,
    };
    threads::registry(state_dir)
        .set_worktree(&thread.id, &cwd)
        .map_err(|err| err.to_string())?;
    Ok(cwd)
}

/// The command line of the turn of `queued`, a thread as it left the
/// queue, in `cwd`: its prompt is made again from its anchor. A thread that
/// ran before resumes its CLI session.
fn queued_turn_argv(
    state_dir: &Path,
    cwd: &Path,
    queued: &ThreadRecord,
) -> Result<Vec<String>, String> {
    let (Some(channel_name), Some(anchor_id)) = (&queued.channel, queued.queued_message_id) else {
        return Err("the queued thread has no channel message".to_owned());
    };
    let channel = channel::open(state_dir, channel_name).map_err(|err| err.to_string())?;
    let anchor = read_message(&channel, anchor_id)
        .ok_or_else(|| format!("the message {anchor_id} of #{channel_name} is gone"))?;
    let agents = agents::list(state_dir);
    let definition = agents
        .iter()
        .find(|definition| definition.name == queued.agent)
        .ok_or_else(|| format!("@{} is no longer an agent of the workspace", queued.agent))?;
    write_agy_role(definition, cwd)?;
    let session_id = queued.session_id.clone().unwrap_or_default();
    // Outside the folder (a git worktree), the relative wiki path is wrong.
    let wiki_index = state_dir.join("wiki").join("index.md");
    let worktree_wiki = (Some(cwd) != state_dir.parent()).then_some(wiki_index.as_path());
    Ok(if queued.turn_message_id.is_some() {
        let prompt = resume_prompt(&channel, &anchor, queued, worktree_wiki);
        adapter::resume_argv(definition, &prompt, &session_id)
    } else {
        let prompt = mention_prompt(&channel, &anchor, worktree_wiki);
        adapter::launch_argv(definition, &prompt, &session_id)
    })
}

/// Writes the custom agent that gives an agy thread its role in `cwd`: agy
/// reads its agents in the folder where it runs.
fn write_agy_role(definition: &AgentDefinition, cwd: &Path) -> Result<(), String> {
    let Some((file, text)) = adapter::agy_role_file(definition) else {
        return Ok(());
    };
    let path = cwd.join(file);
    path.parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&path, text))
        .map_err(|err| format!("cannot write the agy agent {}: {err}", path.display()))
}

fn record_state(
    registry: &threads::ThreadRegistry,
    thread_id: &str,
    state: ThreadState,
    reason: Option<&str>,
) {
    if let Err(err) = registry.set_state(thread_id, state, reason, time::OffsetDateTime::now_utc())
    {
        tracing::warn!(thread = %thread_id, %err, "cannot record the thread state");
    }
}

#[cfg(test)]
impl App {
    /// Registers each background pane of the workspace at `ws_idx` as a
    /// running thread of `#geral` in the thread index, for render profiles.
    pub(crate) fn register_test_threads(&mut self, ws_idx: usize) {
        let root = PathBuf::from("/bench");
        let state_dir = root.join(crate::regents::folder::STATE_DIR);
        let workspace = &mut self.state.workspaces[ws_idx];
        workspace.folder = Some(crate::regents::folder::FolderBinding {
            id: "bench".into(),
            root,
        });
        let panes: Vec<(PaneId, TerminalId)> = workspace
            .background_panes
            .iter()
            .map(|(&pane_id, pane)| (pane_id, pane.attached_terminal_id.clone()))
            .collect();
        let mut records = Vec::new();
        for (number, (pane_id, terminal_id)) in panes.into_iter().enumerate() {
            let id = format!("t{}", number + 1);
            records.push(threads::ThreadRecord {
                id: id.clone(),
                agent: "chief".into(),
                cli: Some(crate::regents::agents::AgentCli::Claude),
                origin: ThreadOrigin::Channel,
                channel: Some("geral".into()),
                origin_message_id: Some(1),
                opener_thread_id: None,
                depth: 1,
                isolation: Some(crate::regents::agents::Isolation::Shared),
                worktree: None,
                state: ThreadState::Active,
                end_reason: None,
                session_id: None,
                turn: 0,
                turn_message_id: Some(1),
                queue_position: None,
                queued_message_id: None,
                created_at: "2026-11-27T18:04:05Z".into(),
                updated_at: "2026-11-27T18:04:05Z".into(),
            });
            self.running_threads.insert(
                pane_id,
                RunningThread {
                    state_dir: state_dir.clone(),
                    thread_id: id,
                    agent: "chief".into(),
                    token: String::new(),
                    terminal_id,
                    progress: ThreadProgress::default(),
                    cli: Some(AgentCli::Claude),
                    session_id: None,
                    channel: Some("geral".into()),
                    turn: 0,
                    turn_message_id: Some(1),
                    decision_turn: false,
                    direct: false,
                    pinned: false,
                    wiki_before: None,
                },
            );
        }
        // The index is newest first.
        records.reverse();
        self.folder_threads.insert("bench".into(), records);
    }
}

#[cfg(test)]
mod tests {
    use super::super::api::test_support::shutdown_test_runtimes;
    use super::*;
    use crate::regents::agents::{AgentCli, Isolation};
    use crate::regents::channel::{Author, AuthorKind, NewMessage};
    use crate::regents::store::TempFolder;
    use serde_json::{json, Value};

    struct Fixture {
        app: App,
        base: TempFolder,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let base = TempFolder::new(&format!("app-threads-{name}"));
            let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut app = App::new(
                &crate::config::Config::default(),
                crate::app::AppPolicy::TEST,
                None,
                api_rx,
                crate::api::EventHub::default(),
            );
            app.state.default_shell =
                super::super::api::test_support::exiting_test_command().into();
            app.state.shell_mode = crate::config::ShellModeConfig::NonLogin;
            app.workspace_registry_path = Some(base.0.join("config").join("workspaces.toml"));
            app.cli_homes = adapter::CliHomes {
                claude: Some(base.0.join("claude")),
                codex: Some(base.0.join("codex")),
                agy: Some(base.0.join("agy")),
            };
            // The thread command line becomes the arguments of a long sleep.
            app.test_thread_prefix = Some(
                ["sh", "-c", "sleep 30", "fake-cli"]
                    .map(str::to_owned)
                    .to_vec(),
            );
            Self { app, base }
        }

        /// What a fake claude writes: the transcript of the session `sid`,
        /// from a sanitized claude 2.1.332 transcript.
        fn transcript(&self, fixture: &str) {
            let project = self.base.0.join("claude").join("projects").join("-projeto");
            std::fs::create_dir_all(&project).unwrap();
            let source = format!(
                "{}/tests/fixtures/regents/claude-2.1.332/{fixture}.jsonl",
                env!("CARGO_MANIFEST_DIR")
            );
            std::fs::copy(source, project.join("sid.jsonl")).unwrap();
        }

        /// A workspace with the channel `geral` and its message 1, the
        /// mention that opens the test threads.
        fn channel_workspace(&mut self) -> (usize, PathBuf, String) {
            let (ws_idx, state_dir) = self.workspace("projeto");
            let workspace_id = self.app.public_workspace_id(ws_idx);
            self.request(
                "channel.create",
                json!({"workspace_id": workspace_id, "channel": "geral"}),
            );
            let posted = self.request(
                "channel.post",
                json!({"workspace_id": workspace_id, "channel": "geral", "body": "pergunta"}),
            );
            assert_eq!(posted["result"]["message"]["id"], 1, "{posted}");
            (ws_idx, state_dir, workspace_id)
        }

        /// The agent of the thread works and goes idle: the thread is done.
        fn finish_turn(&mut self, pane_id: PaneId) {
            self.report(pane_id, &["working", "idle"]);
            assert!(!self.app.running_threads.contains_key(&pane_id));
        }

        /// The agent of the thread reports `states`, in order.
        fn report(&mut self, pane_id: PaneId, states: &[&str]) {
            let public_pane_id = self.public_pane_id(pane_id);
            for state in states {
                let reported = self.request(
                    "pane.report_agent",
                    json!({"pane_id": public_pane_id, "source": "custom:test",
                           "agent": "claude", "state": state}),
                );
                assert!(reported.get("error").is_none(), "{reported}");
            }
        }

        /// A post of the thread `t1` with its credential.
        fn thread_post(&mut self, workspace_id: &str, token: &str) -> Value {
            self.request(
                "channel.post",
                json!({"workspace_id": workspace_id, "channel": "geral", "body": "postei",
                       "origin_thread_id": "t1", "thread_token": token}),
            )
        }

        fn messages(state_dir: &Path) -> Vec<Message> {
            channel::open(state_dir, "geral")
                .unwrap()
                .read(ReadRange::default())
                .unwrap()
        }

        /// Adds a folder workspace and returns its index and state directory.
        fn workspace(&mut self, name: &str) -> (usize, PathBuf) {
            let path = self.base.0.join(name);
            std::fs::create_dir_all(&path).unwrap();
            let path = crate::platform::canonical_path(&path).unwrap();
            let added = self.request(
                "workspace.add",
                json!({"path": path.display().to_string(), "focus": true}),
            );
            assert_eq!(added["result"]["type"], "workspace_added", "{added}");
            // These tests open threads by mention: without a default agent,
            // their messages without a mention open none (#20).
            std::fs::write(path.join(".regents/channels/geral/channel.toml"), "").unwrap();
            let index = self.app.state.active.unwrap();
            (index, path.join(".regents"))
        }

        /// A running thread whose CLI is a long `sleep`.
        fn thread(&mut self, ws_idx: usize, state_dir: &Path) -> PaneId {
            let argv = ["sleep".to_owned(), "30".to_owned()];
            self.app
                .launch_thread(
                    ws_idx,
                    state_dir,
                    NewThread {
                        agent: "chief".into(),
                        cli: AgentCli::Claude,
                        origin: ThreadOrigin::Channel,
                        channel: Some("geral".into()),
                        origin_message_id: Some(1),
                        opener_thread_id: None,
                        depth: 1,
                        isolation: Isolation::Shared,
                        session_id: Some("sid".into()),
                    },
                    &argv,
                )
                .unwrap()
        }

        fn request(&mut self, method: &str, params: Value) -> Value {
            let request = serde_json::from_value(json!({
                "id": "test", "method": method, "params": params
            }))
            .unwrap();
            serde_json::from_str(&self.app.handle_api_request(request)).unwrap()
        }

        fn public_pane_id(&self, pane_id: PaneId) -> String {
            let (ws_idx, _) = self.app.find_pane(pane_id).unwrap();
            self.app.public_pane_id(ws_idx, pane_id).unwrap()
        }

        fn records(state_dir: &Path) -> Vec<threads::ThreadRecord> {
            threads::registry(state_dir).list().unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            shutdown_test_runtimes(&mut self.app);
        }
    }

    /// Codex is only a registry key here: a synthetic manifest that tells
    /// the screens of the fake CLI apart. It never classifies a real CLI.
    const FAKE_MANIFEST: &str = r#"
id = "codex"

[[rules]]
id = "fake-approval"
state = "blocked"
contains = ["FAKE-APPROVAL"]

[[rules]]
id = "fake-working"
state = "working"
contains = ["FAKE-WORKING"]
"#;
    const FAKE_BLOCKED: &str = "FAKE-APPROVAL allow the command? [y/n]";
    const FAKE_WORKING: &str = "FAKE-WORKING running the command";
    const FAKE_IDLE: &str = "> ";

    /// The synthetic manifest as the local override of the process; the
    /// drop restores the configuration directory.
    struct FakeManifest {
        _lock: std::sync::MutexGuard<'static, ()>,
        old_config: Option<std::ffi::OsString>,
        _dir: TempFolder,
    }

    impl FakeManifest {
        fn install(name: &str) -> Self {
            let lock = crate::config::test_config_env_lock()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let dir = TempFolder::new(&format!("fake-manifest-{name}"));
            let old_config = std::env::var_os("XDG_CONFIG_HOME");
            std::env::set_var("XDG_CONFIG_HOME", &dir.0);
            let path = crate::config::config_dir()
                .join("agent-detection")
                .join("codex.toml");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, FAKE_MANIFEST).unwrap();
            crate::detect::manifest::reload_manifests();
            Self {
                _lock: lock,
                old_config,
                _dir: dir,
            }
        }
    }

    impl Drop for FakeManifest {
        fn drop(&mut self) {
            match self.old_config.take() {
                Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
            crate::detect::manifest::reload_manifests();
        }
    }

    impl Fixture {
        /// The fake CLI of the thread draws `screen`; the synthetic manifest
        /// classifies the detection text, and the state reaches the app as
        /// a detection event.
        fn show(&mut self, pane_id: PaneId, screen: &str) -> crate::detect::AgentState {
            let terminal_id = self.app.running_threads[&pane_id].terminal_id.clone();
            let runtime = self.app.terminal_runtimes.get(&terminal_id).unwrap();
            runtime.test_process_pty_bytes(format!("\x1b[2J\x1b[H{screen}").as_bytes());
            let text = runtime.detection_text();
            let state = crate::detect::detect_state(Some(crate::detect::Agent::Codex), &text);
            self.app
                .handle_internal_event(crate::events::AppEvent::StateChanged {
                    pane_id,
                    agent: Some(crate::detect::Agent::Codex),
                    state,
                    visible_blocker: state == crate::detect::AgentState::Blocked,
                    visible_working: state == crate::detect::AgentState::Working,
                    process_exited: false,
                    observed_at: std::time::Instant::now(),
                });
            self.app.state.assert_invariants_for_test();
            state
        }

        /// `agent_status` of the thread `t1` in `thread.list`.
        fn listed_status(&mut self) -> Value {
            let listed = self.request("thread.list", json!({}));
            listed["result"]["threads"][0]["agent_status"].clone()
        }

        /// Bodies of the system messages of `geral`.
        fn system_bodies(state_dir: &Path) -> Vec<String> {
            Self::messages(state_dir)
                .into_iter()
                .filter(|message| message.author.kind == AuthorKind::System)
                .map(|message| message.body)
                .collect()
        }

        fn exit(&mut self, pane_id: PaneId) {
            self.app
                .handle_internal_event(crate::events::AppEvent::PaneDied {
                    pane_id,
                    exit_reason: crate::platform::ChildExitReason::Exited,
                });
            self.app.state.assert_invariants_for_test();
        }
    }

    const BLOCKED_MESSAGE: &str = "@chief precisa de aprovação";

    #[tokio::test]
    async fn a_block_posts_one_system_message_and_the_approval_clears_the_highlight() {
        let _manifest = FakeManifest::install("approve");
        let mut fixture = Fixture::new("blocked-approve");
        let (ws_idx, state_dir, _) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        use crate::detect::AgentState;

        assert_eq!(fixture.show(pane_id, FAKE_WORKING), AgentState::Working);
        assert_eq!(fixture.listed_status(), "working");
        assert_eq!(fixture.show(pane_id, FAKE_BLOCKED), AgentState::Blocked);
        assert_eq!(fixture.listed_status(), "blocked");
        let indexed = fixture.app.workspace_thread_infos(ws_idx);
        assert_eq!(
            indexed[0].agent_status,
            Some(crate::api::schema::AgentStatus::Blocked)
        );
        // The same block again, as a repeated detection: no second message.
        fixture.show(pane_id, FAKE_BLOCKED);
        assert_eq!(Fixture::system_bodies(&state_dir), [BLOCKED_MESSAGE]);

        // The approval in the popup: the agent works again.
        assert_eq!(fixture.show(pane_id, FAKE_WORKING), AgentState::Working);

        assert_eq!(fixture.listed_status(), "working");
        assert_eq!(Fixture::system_bodies(&state_dir), [BLOCKED_MESSAGE]);
        assert_eq!(Fixture::records(&state_dir)[0].state, ThreadState::Active);
        let read = fixture.request("channel.read", json!({"channel": "geral"}));
        let system = &read["result"]["messages"][1];
        assert_eq!(system["author"]["kind"], "system", "{read}");
        assert_eq!(system["author"]["id"], "regents", "{read}");
        assert_eq!(system["origin_thread_id"], "t1", "{read}");
    }

    #[tokio::test]
    async fn each_new_block_posts_one_more_message() {
        let _manifest = FakeManifest::install("again");
        let mut fixture = Fixture::new("blocked-again");
        let (ws_idx, state_dir, _) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);

        for screen in [FAKE_BLOCKED, FAKE_WORKING, FAKE_BLOCKED, FAKE_WORKING] {
            fixture.show(pane_id, screen);
        }

        assert_eq!(
            Fixture::system_bodies(&state_dir),
            [BLOCKED_MESSAGE, BLOCKED_MESSAGE]
        );
    }

    #[tokio::test]
    async fn a_system_message_that_mentions_an_agent_opens_no_thread() {
        let _manifest = FakeManifest::install("no-thread");
        let mut fixture = Fixture::new("blocked-no-thread");
        let (ws_idx, state_dir, _) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);

        fixture.show(pane_id, FAKE_BLOCKED);

        let messages = Fixture::messages(&state_dir);
        assert!(messages[1].body.contains("@chief"));
        assert!(messages[1].mentions.is_empty());
        assert_eq!(Fixture::records(&state_dir).len(), 1);
        assert_eq!(fixture.app.running_threads.len(), 1);
    }

    #[tokio::test]
    async fn a_block_that_ends_in_idle_without_work_keeps_the_thread_running() {
        let _manifest = FakeManifest::install("idle");
        let mut fixture = Fixture::new("blocked-idle");
        let (ws_idx, state_dir, _) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);

        fixture.show(pane_id, FAKE_BLOCKED);
        assert_eq!(
            fixture.show(pane_id, FAKE_IDLE),
            crate::detect::AgentState::Idle
        );

        assert!(fixture.app.running_threads.contains_key(&pane_id));
        assert_eq!(Fixture::records(&state_dir)[0].state, ThreadState::Active);
        assert_eq!(fixture.listed_status(), "idle", "the highlight is gone");
        assert_eq!(Fixture::system_bodies(&state_dir), [BLOCKED_MESSAGE]);

        fixture.show(pane_id, FAKE_WORKING);
        fixture.show(pane_id, FAKE_IDLE);

        assert!(fixture.app.running_threads.is_empty());
        assert_eq!(Fixture::records(&state_dir)[0].state, ThreadState::Done);
    }

    #[tokio::test]
    async fn a_cli_that_exits_while_blocked_fails_and_says_so() {
        let _manifest = FakeManifest::install("exit");
        let mut fixture = Fixture::new("blocked-exit");
        let (ws_idx, state_dir, _) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        fixture.show(pane_id, FAKE_WORKING);
        fixture.show(pane_id, FAKE_BLOCKED);

        fixture.exit(pane_id);

        let record = &Fixture::records(&state_dir)[0];
        assert_eq!(record.state, ThreadState::Failed);
        let reason = "the agent CLI exited while it waited for approval";
        assert_eq!(record.end_reason.as_deref(), Some(reason));
        assert_eq!(fixture.listed_status(), Value::Null);
        assert_eq!(
            Fixture::system_bodies(&state_dir),
            [
                BLOCKED_MESSAGE.to_owned(),
                format!("a thread de @chief falhou: {reason}")
            ]
        );
        let agent_posts = Fixture::messages(&state_dir)
            .iter()
            .filter(|message| message.author.kind == AuthorKind::Agent)
            .count();
        assert_eq!(agent_posts, 0, "a failed turn captures no reply");
    }

    #[tokio::test]
    async fn a_cli_that_exits_before_any_work_fails_and_says_so() {
        let mut fixture = Fixture::new("exit-no-work");
        let (ws_idx, state_dir, _) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);

        fixture.exit(pane_id);

        assert_eq!(Fixture::records(&state_dir)[0].state, ThreadState::Failed);
        assert_eq!(
            Fixture::system_bodies(&state_dir),
            ["a thread de @chief falhou: the agent CLI exited before it did any work"]
        );
    }

    #[tokio::test]
    async fn closing_the_pane_of_a_blocked_thread_fails_it_and_clears_the_highlight() {
        let _manifest = FakeManifest::install("close");
        let mut fixture = Fixture::new("blocked-close");
        let (ws_idx, state_dir, _) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        fixture.show(pane_id, FAKE_BLOCKED);
        let public_pane_id = fixture.public_pane_id(pane_id);

        let closed = fixture.request("pane.close", json!({"pane_id": public_pane_id}));

        assert!(closed.get("error").is_none(), "{closed}");
        fixture.app.state.assert_invariants_for_test();
        let record = &Fixture::records(&state_dir)[0];
        assert_eq!(record.state, ThreadState::Failed);
        assert_eq!(record.end_reason.as_deref(), Some(PANE_CLOSED));
        assert_eq!(fixture.listed_status(), Value::Null);
        assert_eq!(
            Fixture::system_bodies(&state_dir),
            [
                BLOCKED_MESSAGE.to_owned(),
                format!("a thread de @chief falhou: {PANE_CLOSED}")
            ]
        );
    }

    #[tokio::test]
    async fn a_handoff_interrupts_a_blocked_thread_once() {
        let _manifest = FakeManifest::install("handoff");
        let mut fixture = Fixture::new("blocked-handoff");
        let (ws_idx, state_dir, _) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        fixture.show(pane_id, FAKE_BLOCKED);

        fixture.app.interrupt_running_threads();

        fixture.app.state.assert_invariants_for_test();
        assert_eq!(
            Fixture::records(&state_dir)[0].state,
            ThreadState::Interrupted
        );
        assert_eq!(fixture.listed_status(), Value::Null);
        assert_eq!(
            Fixture::system_bodies(&state_dir),
            [
                BLOCKED_MESSAGE.to_owned(),
                format!("a thread de @chief foi interrompida: {SERVER_HANDOFF}")
            ]
        );
    }

    #[tokio::test]
    async fn a_new_server_shows_no_highlight_and_repeats_no_message_of_a_blocked_thread() {
        let _manifest = FakeManifest::install("restart");
        let mut old = Fixture::new("blocked-restart-old");
        let (ws_idx, state_dir, _) = old.channel_workspace();
        let pane_id = old.thread(ws_idx, &state_dir);
        old.show(pane_id, FAKE_BLOCKED);
        let folder = state_dir.parent().unwrap().to_path_buf();

        // A cold restart: the old server dies without a handoff and handles
        // no more events, and a new one opens the same folder.
        shutdown_test_runtimes(&mut old.app);
        let mut new = Fixture::new("blocked-restart-new");
        let added = new.request(
            "workspace.add",
            json!({"path": folder.display().to_string(), "focus": true}),
        );
        assert_eq!(added["result"]["type"], "workspace_added", "{added}");
        let ws_idx = new.app.state.active.unwrap();
        new.app.state.assert_invariants_for_test();

        let indexed = new.app.workspace_thread_infos(ws_idx);
        assert_eq!(indexed.len(), 1);
        assert_eq!(indexed[0].agent_status, None, "no stuck highlight");
        assert_eq!(
            indexed[0].state,
            crate::api::schema::ThreadState::Interrupted
        );
        assert_eq!(new.listed_status(), Value::Null);
        assert!(new.app.running_threads.is_empty());
        let interrupted = format!("a thread de @chief foi interrompida: {SERVER_RESTARTED}");
        assert_eq!(
            Fixture::system_bodies(&state_dir),
            [BLOCKED_MESSAGE.to_owned(), interrupted.clone()]
        );

        // A later folder check says nothing again.
        new.app.refresh_folder_connections();
        assert_eq!(
            Fixture::system_bodies(&state_dir),
            [BLOCKED_MESSAGE.to_owned(), interrupted]
        );
    }

    // Spec #1 (#19 with #26): a direct conversation that the old server ran
    // is interrupted too, and says nothing in a channel.
    #[tokio::test]
    async fn a_new_server_interrupts_an_orphan_direct_conversation() {
        let mut old = Fixture::new("direct-restart-old");
        let (_, state_dir, _) = old.channel_workspace();
        threads::registry(&state_dir)
            .create(
                NewThread {
                    agent: "chief".into(),
                    cli: AgentCli::Claude,
                    origin: ThreadOrigin::Direct,
                    channel: None,
                    origin_message_id: None,
                    opener_thread_id: None,
                    depth: 1,
                    isolation: Isolation::Shared,
                    session_id: None,
                },
                time::OffsetDateTime::now_utc(),
            )
            .unwrap();
        shutdown_test_runtimes(&mut old.app);
        let folder = state_dir.parent().unwrap().to_path_buf();

        let mut new = Fixture::new("direct-restart-new");
        let added = new.request(
            "workspace.add",
            json!({"path": folder.display().to_string(), "focus": true}),
        );

        assert_eq!(added["result"]["type"], "workspace_added", "{added}");
        assert_eq!(
            Fixture::records(&state_dir)[0].state,
            ThreadState::Interrupted
        );
        assert_eq!(Fixture::system_bodies(&state_dir), Vec::<String>::new());
    }

    // review 26-r1 (restore): the session file keeps the pane of a direct
    // conversation without an agent session to resume, so a restart brings
    // it back as a shell, not as a CLI without the role and the credential.
    #[tokio::test]
    async fn the_session_file_does_not_resume_the_cli_of_a_direct_conversation() {
        let mut fixture = Fixture::new("direct-session-file");
        let (_, _, workspace_id) = fixture.channel_workspace();
        let opened = fixture.request(
            "thread.direct.open",
            json!({"workspace_id": workspace_id, "name": "chief"}),
        );
        assert!(opened.get("error").is_none(), "{opened}");
        let pane_id = fixture.running_pane("t1");
        let terminal_id = fixture.app.running_threads[&pane_id].terminal_id.clone();
        // What the claude integration of herdr reports for the pane.
        let session = crate::agent_resume::PersistedAgentSession {
            source: "herdr:claude".into(),
            agent: "claude".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id("sid").unwrap(),
        };
        let terminals = &mut fixture.app.state.terminals;
        terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_persisted_agent_session(session);

        let super::super::session::SessionSaveJob::Save { snapshot, .. } =
            fixture.app.capture_session_save_job()
        else {
            panic!("the session has workspaces");
        };

        let saved = snapshot
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .find_map(|tab| tab.panes.get(&pane_id.raw()))
            .expect("the pane stays in the layout");
        assert!(saved.agent_session.is_none(), "{:?}", saved.agent_session);
        assert!(saved.agent_resume.is_none());
        assert!(saved.launch_argv.is_none());
        assert_eq!(saved.label, None);
    }

    // review 26-r1 (live handoff): before a handoff, a direct conversation
    // becomes interrupted and its pane closes, so the new server shows no CLI
    // of an interrupted thread. The handoff itself needs the `live_handoff`
    // test binary; this test covers the step that it calls.
    #[tokio::test]
    async fn a_handoff_closes_the_pane_of_an_interrupted_direct_conversation() {
        let mut fixture = Fixture::new("direct-handoff");
        let (_, state_dir, workspace_id) = fixture.channel_workspace();
        let opened = fixture.request(
            "thread.direct.open",
            json!({"workspace_id": workspace_id, "name": "chief"}),
        );
        assert!(opened.get("error").is_none(), "{opened}");
        let pane_id = fixture.running_pane("t1");

        fixture.app.release_layout_threads_for_handoff();

        let record = &Fixture::records(&state_dir)[0];
        assert_eq!(record.state, ThreadState::Interrupted);
        assert_eq!(record.end_reason.as_deref(), Some(SERVER_HANDOFF));
        assert!(fixture.app.find_pane(pane_id).is_none(), "the pane is open");
        assert!(fixture.app.running_threads.is_empty());
        assert_eq!(Fixture::system_bodies(&state_dir), Vec::<String>::new());
    }

    // review 26-r2a: when the pane of the direct conversation is the last
    // pane of its workspace, the handoff keeps the workspace and the pane
    // and stops only the CLI. Also when closing the workspace would ask for
    // a confirmation (a worktree group with `confirm_close`).
    #[tokio::test]
    async fn a_handoff_keeps_the_workspace_of_a_direct_conversation_in_its_last_pane() {
        for confirm_close in [false, true] {
            let mut fixture = Fixture::new("direct-handoff-last-pane");
            let (ws_idx, state_dir, workspace_id) = fixture.channel_workspace();
            let opened = fixture.request(
                "thread.direct.open",
                json!({"workspace_id": workspace_id, "name": "chief"}),
            );
            assert!(opened.get("error").is_none(), "{opened}");
            let pane_id = fixture.running_pane("t1");
            let original = fixture.app.state.workspaces[ws_idx].tabs[0]
                .layout
                .pane_ids()
                .into_iter()
                .find(|id| *id != pane_id)
                .unwrap();
            let original = fixture.public_pane_id(original);
            let closed = fixture.request("pane.close", json!({"pane_id": original}));
            assert!(closed.get("error").is_none(), "{closed}");
            if confirm_close {
                let (linked_idx, _) = fixture.workspace("linked");
                let space = |checkout: &str, is_linked_worktree| {
                    Some(crate::workspace::WorktreeSpaceMembership {
                        key: "repo-key".into(),
                        label: "projeto".into(),
                        repo_root: "/repo/projeto".into(),
                        checkout_path: checkout.into(),
                        is_linked_worktree,
                    })
                };
                let workspaces = &mut fixture.app.state.workspaces;
                workspaces[ws_idx].worktree_space = space("/repo/projeto", false);
                workspaces[linked_idx].worktree_space = space("/repo/linked", true);
                fixture.app.state.confirm_close = true;
                assert!(fixture
                    .app
                    .state
                    .confirm_implicit_worktree_group_close(ws_idx));
            }
            let workspaces = fixture.app.state.workspaces.len();
            let terminal_id = fixture
                .app
                .find_pane(pane_id)
                .unwrap()
                .1
                .attached_terminal_id
                .clone();
            let cli_pid = fixture
                .app
                .terminal_runtimes
                .get(&terminal_id)
                .unwrap()
                .child_pid();

            fixture.app.release_layout_threads_for_handoff();

            let record = &Fixture::records(&state_dir)[0];
            assert_eq!(record.state, ThreadState::Interrupted);
            assert_eq!(record.end_reason.as_deref(), Some(SERVER_HANDOFF));
            assert_eq!(
                fixture.app.state.workspaces.len(),
                workspaces,
                "{confirm_close}"
            );
            assert!(fixture.app.find_pane(pane_id).is_some(), "{confirm_close}");
            let shell_pid = fixture
                .app
                .terminal_runtimes
                .get(&terminal_id)
                .unwrap()
                .child_pid();
            assert_ne!(shell_pid, cli_pid, "the CLI still runs in the pane");
            assert!(fixture.app.running_threads.is_empty());
            fixture.app.state.assert_invariants_for_test();
        }
    }

    impl Fixture {
        /// `thread.pin` of `t1`.
        fn pin(&mut self, workspace_id: &str) -> Value {
            self.request(
                "thread.pin",
                json!({"workspace_id": workspace_id, "thread_id": "t1"}),
            )
        }

        /// The pane of the layout of the workspace at `ws_idx` other than
        /// `pane_id` closes, so `pane_id` is its last pane.
        fn close_other_panes(&mut self, ws_idx: usize, pane_id: PaneId) {
            let others: Vec<PaneId> = self.app.state.workspaces[ws_idx].tabs[0]
                .layout
                .pane_ids()
                .into_iter()
                .filter(|id| *id != pane_id)
                .collect();
            for other in others {
                let other = self.public_pane_id(other);
                let closed = self.request("pane.close", json!({"pane_id": other}));
                assert!(closed.get("error").is_none(), "{closed}");
            }
        }

        fn child_pid(&self, pane_id: PaneId) -> Option<u32> {
            let (_, pane) = self.app.find_pane(pane_id)?;
            self.app
                .terminal_runtimes
                .get(&pane.attached_terminal_id)?
                .child_pid()
        }
    }

    // critério 27.1: the pin moves the background pane, with its terminal,
    // its public ID and its process, into the layout, focuses it and closes
    // the popup of the thread.
    #[tokio::test]
    async fn the_pin_moves_the_thread_pane_into_the_layout_and_closes_its_popup() {
        let mut fixture = Fixture::new("pin");
        let (ws_idx, state_dir, workspace_id) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        let terminal_id = fixture.app.running_threads[&pane_id].terminal_id.clone();
        let public_pane_id = fixture.public_pane_id(pane_id);
        let pid = fixture.child_pid(pane_id);
        let opened = fixture.request(
            "thread.open",
            json!({"workspace_id": workspace_id, "thread_id": "t1"}),
        );
        assert!(opened.get("error").is_none(), "{opened}");
        let popup_thread = fixture.app.popup_thread().map(|thread| thread.thread_id);
        assert_eq!(popup_thread.as_deref(), Some("t1"));

        let pinned = fixture.pin(&workspace_id);

        assert_eq!(pinned["result"]["thread"]["state"], "active", "{pinned}");
        assert_eq!(
            pinned["result"]["thread"]["pane_id"],
            public_pane_id.as_str()
        );
        let workspace = &fixture.app.state.workspaces[ws_idx];
        assert!(workspace.find_tab_index_for_pane(pane_id).is_some());
        assert!(!workspace.is_background_pane(pane_id));
        assert_eq!(workspace.focused_pane_id(), Some(pane_id));
        assert_eq!(workspace.terminal_id(pane_id), Some(&terminal_id));
        assert_eq!(fixture.public_pane_id(pane_id), public_pane_id);
        assert!(pid.is_some());
        assert_eq!(fixture.child_pid(pane_id), pid, "the CLI started again");
        assert!(fixture.app.state.popup_pane.is_none(), "the popup is open");
        assert!(fixture.app.popup_thread().is_none());
        fixture.app.state.assert_invariants_for_test();

        // A pinned thread opens as its pane of the layout, and a second pin
        // changes nothing.
        let again = fixture.pin(&workspace_id);
        assert!(again.get("error").is_none(), "{again}");
        let opened = fixture.request(
            "thread.open",
            json!({"workspace_id": workspace_id, "thread_id": "t1"}),
        );
        assert!(opened.get("error").is_none(), "{opened}");
        assert!(fixture.app.state.popup_pane.is_none());
        assert_eq!(fixture.child_pid(pane_id), pid);
        fixture.app.state.assert_invariants_for_test();
    }

    // critério 27.2: a pinned thread is the same thread: an idle still ends
    // it done, and then its pane leaves the layout. When that pane is the
    // last one of its workspace, it stays as a shell and the workspace stays.
    #[tokio::test]
    async fn a_pinned_thread_ends_as_before_and_its_pane_closes() {
        for last_pane in [false, true] {
            let mut fixture = Fixture::new("pin-end");
            let (ws_idx, state_dir, workspace_id) = fixture.channel_workspace();
            let pane_id = fixture.thread(ws_idx, &state_dir);
            let pinned = fixture.pin(&workspace_id);
            assert!(pinned.get("error").is_none(), "{pinned}");
            if last_pane {
                fixture.close_other_panes(ws_idx, pane_id);
            }
            let cli_pid = fixture.child_pid(pane_id);
            let workspaces = fixture.app.state.workspaces.len();

            fixture.finish_turn(pane_id);

            assert_eq!(Fixture::records(&state_dir)[0].state, ThreadState::Done);
            assert_eq!(fixture.app.state.workspaces.len(), workspaces);
            assert_eq!(fixture.app.find_pane(pane_id).is_some(), last_pane);
            if last_pane {
                assert_ne!(fixture.child_pid(pane_id), cli_pid, "the CLI still runs");
            }
            fixture.app.state.assert_invariants_for_test();
        }
    }

    // review 27 (fechar e sair): closing the pane of a pinned thread ends it
    // failed, as for a background pane, and the exit of its CLI ends it with
    // the state of the exit. Each time, its pane leaves the layout once.
    #[tokio::test]
    async fn closing_or_exiting_a_pinned_thread_ends_it_and_removes_its_pane() {
        for exit in [false, true] {
            let mut fixture = Fixture::new("pin-close");
            let (ws_idx, state_dir, workspace_id) = fixture.channel_workspace();
            let pane_id = fixture.thread(ws_idx, &state_dir);
            let pinned = fixture.pin(&workspace_id);
            assert!(pinned.get("error").is_none(), "{pinned}");
            let panes = fixture.app.state.workspaces[ws_idx].tabs[0]
                .layout
                .pane_count();

            if exit {
                fixture.exit(pane_id);
            } else {
                let public_pane_id = fixture.public_pane_id(pane_id);
                let closed = fixture.request("pane.close", json!({"pane_id": public_pane_id}));
                assert!(closed.get("error").is_none(), "{closed}");
            }

            let record = &Fixture::records(&state_dir)[0];
            assert_eq!(record.state, ThreadState::Failed, "{exit}");
            let reason = if exit {
                "the agent CLI exited before it did any work"
            } else {
                PANE_CLOSED
            };
            assert_eq!(record.end_reason.as_deref(), Some(reason));
            assert!(fixture.app.find_pane(pane_id).is_none(), "{exit}");
            let layout = &fixture.app.state.workspaces[ws_idx].tabs[0].layout;
            assert_eq!(layout.pane_count(), panes - 1, "{exit}");
            assert!(fixture.app.running_threads.is_empty());
            fixture.app.state.assert_invariants_for_test();
        }
    }

    // critério 27.3: the session file keeps the pane of a pinned thread in
    // the layout with its label, without the CLI: a restart brings it back
    // as a shell, and the thread is interrupted (#19).
    #[tokio::test]
    async fn the_session_file_keeps_a_pinned_thread_pane_without_its_cli() {
        let mut fixture = Fixture::new("pin-session-file");
        let (ws_idx, state_dir, workspace_id) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        let pinned = fixture.pin(&workspace_id);
        assert!(pinned.get("error").is_none(), "{pinned}");
        let terminal_id = fixture.app.running_threads[&pane_id].terminal_id.clone();
        let session = crate::agent_resume::PersistedAgentSession {
            source: "herdr:claude".into(),
            agent: "claude".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id("sid").unwrap(),
        };
        let terminals = &mut fixture.app.state.terminals;
        terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_persisted_agent_session(session);

        let super::super::session::SessionSaveJob::Save { snapshot, .. } =
            fixture.app.capture_session_save_job()
        else {
            panic!("the session has workspaces");
        };

        let saved = snapshot
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .find_map(|tab| tab.panes.get(&pane_id.raw()))
            .expect("the pane is in the layout");
        assert_eq!(saved.label.as_deref(), Some("@chief · t1"));
        assert!(saved.agent_session.is_none(), "{:?}", saved.agent_session);
        assert!(saved.agent_resume.is_none());
        assert!(saved.launch_argv.is_none());
    }

    // critério 27.3 (handoff): before a live handoff, a pinned thread becomes
    // interrupted, says so in its channel, and its pane stays in the layout as
    // a shell with its label, so the new server shows no CLI of an
    // interrupted thread.
    #[tokio::test]
    async fn a_handoff_keeps_the_pane_of_an_interrupted_pinned_thread_as_a_shell() {
        let mut fixture = Fixture::new("pin-handoff");
        let (ws_idx, state_dir, workspace_id) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        let pinned = fixture.pin(&workspace_id);
        assert!(pinned.get("error").is_none(), "{pinned}");
        let cli_pid = fixture.child_pid(pane_id);

        fixture.app.release_layout_threads_for_handoff();

        let record = &Fixture::records(&state_dir)[0];
        assert_eq!(record.state, ThreadState::Interrupted);
        assert_eq!(record.end_reason.as_deref(), Some(SERVER_HANDOFF));
        assert_eq!(
            Fixture::system_bodies(&state_dir),
            [format!(
                "a thread de @chief foi interrompida: {SERVER_HANDOFF}"
            )]
        );
        let (_, pane) = fixture.app.find_pane(pane_id).expect("the pane closed");
        let terminal = &fixture.app.state.terminals[&pane.attached_terminal_id];
        assert_eq!(terminal.manual_label.as_deref(), Some("@chief · t1"));
        assert!(fixture.child_pid(pane_id).is_some());
        assert_ne!(fixture.child_pid(pane_id), cli_pid, "the CLI still runs");
        assert!(fixture.app.running_threads.is_empty());
        fixture.app.state.assert_invariants_for_test();
    }

    #[tokio::test]
    async fn only_a_running_thread_can_be_pinned() {
        let mut fixture = Fixture::new("pin-not-running");
        let (ws_idx, state_dir, workspace_id) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        fixture.finish_turn(pane_id);

        let refused = fixture.pin(&workspace_id);

        assert_eq!(refused["error"]["code"], "thread_not_running", "{refused}");
        fixture.app.state.assert_invariants_for_test();
    }

    #[tokio::test]
    async fn a_cli_that_cannot_start_fails_with_a_system_message() {
        let mut fixture = Fixture::new("spawn-fails");
        let (ws_idx, state_dir, workspace_id) = fixture.channel_workspace();
        let not_executable = fixture.base.0.join("fake-cli");
        std::fs::write(&not_executable, "#!/bin/sh\n").unwrap();
        let cases = [
            "regents-fake-cli-not-in-path".to_owned(),
            not_executable.display().to_string(),
        ];

        for (index, program) in cases.iter().enumerate() {
            fixture.app.test_thread_prefix = Some(vec![program.clone()]);
            fixture.mention(&workspace_id, "geral", "@chief faça");
            fixture.app.state.assert_invariants_for_test();

            let record = &Fixture::records(&state_dir)[index];
            assert_eq!(record.state, ThreadState::Failed, "{program}");
            let reason = record.end_reason.clone().unwrap();
            assert!(
                reason.starts_with(&format!("cannot start {program}")),
                "{reason}"
            );
            let messages = Fixture::messages(&state_dir);
            let system = messages.last().unwrap();
            assert_eq!(system.author.kind, AuthorKind::System);
            assert_eq!(
                system.body,
                format!("a thread de @chief não iniciou: {reason}")
            );
            assert_eq!(system.origin_thread_id, Some(record.id.clone()));
        }
        assert!(fixture.app.running_threads.is_empty());
        assert!(fixture.app.state.workspaces[ws_idx]
            .background_panes
            .is_empty());
    }

    #[tokio::test]
    async fn a_mention_of_an_unknown_agent_posts_a_system_message_and_opens_no_thread() {
        let mut fixture = Fixture::new("unknown-mention");
        let (_, state_dir, workspace_id) = fixture.channel_workspace();

        let posted = fixture.request(
            "channel.post",
            json!({"workspace_id": workspace_id, "channel": "geral",
                   "body": "@ninguem e @outro, olá; rafael@chief.com"}),
        );

        assert!(posted.get("error").is_none(), "{posted}");
        assert_eq!(
            Fixture::system_bodies(&state_dir),
            ["@ninguem, @outro não são agentes deste workspace"]
        );
        assert!(Fixture::records(&state_dir).is_empty());
        assert!(fixture.app.running_threads.is_empty());
        fixture.app.state.assert_invariants_for_test();

        fixture.request(
            "channel.post",
            json!({"workspace_id": workspace_id, "channel": "geral", "body": "@ninguem?"}),
        );
        assert_eq!(
            Fixture::system_bodies(&state_dir)
                .last()
                .map(String::as_str),
            Some("@ninguem não é um agente deste workspace")
        );
    }

    #[tokio::test]
    async fn closing_the_workspace_ends_its_threads() {
        let mut fixture = Fixture::new("close-ws");
        let (ws_idx, state_dir) = fixture.workspace("projeto");
        let pane_id = fixture.thread(ws_idx, &state_dir);
        let terminal_id = fixture.app.running_threads[&pane_id].terminal_id.clone();
        let workspace_id = fixture.app.public_workspace_id(ws_idx);

        let closed = fixture.request("workspace.close", json!({"workspace_id": workspace_id}));

        assert!(closed.get("error").is_none(), "{closed}");
        assert!(fixture.app.running_threads.is_empty());
        assert!(fixture.app.terminal_runtimes.get(&terminal_id).is_none());
        assert!(!fixture.app.state.terminals.contains_key(&terminal_id));
        let records = Fixture::records(&state_dir);
        assert_eq!(records[0].state, ThreadState::Failed);
        assert_eq!(records[0].end_reason.as_deref(), Some(PANE_CLOSED));
        assert!(
            fixture.app.end_exited_thread(pane_id),
            "the exit is expected"
        );
    }

    #[tokio::test]
    async fn pane_close_on_a_thread_pane_ends_the_thread() {
        let mut fixture = Fixture::new("pane-close");
        let (ws_idx, state_dir) = fixture.workspace("projeto");
        let pane_id = fixture.thread(ws_idx, &state_dir);
        let terminal_id = fixture.app.running_threads[&pane_id].terminal_id.clone();
        let public_pane_id = fixture.public_pane_id(pane_id);

        let closed = fixture.request("pane.close", json!({"pane_id": public_pane_id}));

        assert!(closed.get("error").is_none(), "{closed}");
        assert!(fixture.app.running_threads.is_empty());
        assert!(fixture.app.find_pane(pane_id).is_none());
        assert!(fixture.app.state.workspaces[ws_idx]
            .background_panes
            .is_empty());
        assert!(fixture.app.terminal_runtimes.get(&terminal_id).is_none());
        fixture.app.state.assert_invariants_for_test();
        let records = Fixture::records(&state_dir);
        assert_eq!(records[0].state, ThreadState::Failed);
        assert_eq!(records[0].end_reason.as_deref(), Some(PANE_CLOSED));
    }

    #[tokio::test]
    async fn agent_lookups_find_a_thread_pane_but_focus_refuses_it() {
        let mut fixture = Fixture::new("agent");
        let (ws_idx, state_dir) = fixture.workspace("projeto");
        let pane_id = fixture.thread(ws_idx, &state_dir);
        let public_pane_id = fixture.public_pane_id(pane_id);
        let reported = fixture.request(
            "pane.report_agent",
            json!({"pane_id": public_pane_id, "source": "custom:test", "agent": "claude",
                   "state": "working"}),
        );
        assert!(reported.get("error").is_none(), "{reported}");

        let got = fixture.request("agent.get", json!({"target": public_pane_id}));
        let read = fixture.request(
            "agent.read",
            json!({"target": public_pane_id, "source": "recent", "format": "text"}),
        );
        let focus = fixture.request("agent.focus", json!({"target": public_pane_id}));

        assert_eq!(got["result"]["agent"]["pane_id"], public_pane_id, "{got}");
        assert_eq!(got["result"]["agent"]["tab_id"], "", "{got}");
        assert_eq!(read["result"]["read"]["pane_id"], public_pane_id, "{read}");
        assert_eq!(focus["error"]["code"], "agent_not_in_tab", "{focus}");
    }

    #[tokio::test]
    async fn a_running_thread_opens_as_a_popup_that_closes_without_ending_it() {
        let mut fixture = Fixture::new("popup-running");
        let (ws_idx, state_dir) = fixture.workspace("projeto");
        let pane_id = fixture.thread(ws_idx, &state_dir);
        let terminal_id = fixture.app.running_threads[&pane_id].terminal_id.clone();
        let public_pane_id = fixture.public_pane_id(pane_id);
        fixture.request(
            "pane.report_agent",
            json!({"pane_id": public_pane_id, "source": "custom:test", "agent": "claude",
                   "state": "blocked"}),
        );

        let listed = fixture.request("thread.list", json!({}));
        let indexed = fixture.app.workspace_thread_infos(ws_idx);
        let opened = fixture.request("thread.open", json!({"thread_id": "t1"}));

        assert_eq!(
            listed["result"]["threads"][0]["agent_status"], "blocked",
            "{listed}"
        );
        assert_eq!(indexed.len(), 1);
        assert_eq!(
            indexed[0].agent_status,
            Some(crate::api::schema::AgentStatus::Blocked)
        );
        assert!(opened.get("error").is_none(), "{opened}");
        let popup = fixture.app.state.popup_pane.as_ref().unwrap();
        assert!(popup.thread);
        assert_eq!(popup.pane_id, pane_id);
        assert_eq!(
            fixture.app.state.terminals[&terminal_id]
                .manual_label
                .as_deref(),
            Some("@chief · t1")
        );
        fixture.app.state.assert_invariants_for_test();

        let closed = fixture.request("popup.close", json!({}));

        assert!(closed.get("error").is_none(), "{closed}");
        assert!(fixture.app.state.popup_pane.is_none());
        assert!(fixture.app.running_threads.contains_key(&pane_id));
        assert!(fixture.app.terminal_runtimes.get(&terminal_id).is_some());
        assert!(fixture.app.state.terminals.contains_key(&terminal_id));
        assert_eq!(Fixture::records(&state_dir)[0].state, ThreadState::Active);
    }

    #[tokio::test]
    async fn an_ended_thread_keeps_its_output_and_opens_it_read_only() {
        let mut fixture = Fixture::new("popup-ended");
        let (ws_idx, state_dir) = fixture.workspace("projeto");
        let pane_id = fixture.thread(ws_idx, &state_dir);
        fixture.request("thread.open", json!({"thread_id": "t1"}));
        let public_pane_id = fixture.public_pane_id(pane_id);

        fixture.request("pane.close", json!({"pane_id": public_pane_id}));

        assert!(
            fixture.app.state.popup_pane.is_none(),
            "the popup closes with its thread"
        );
        assert!(threads::has_output(&state_dir, "t1"));
        let indexed = fixture.app.workspace_thread_infos(ws_idx);
        assert_eq!(indexed[0].state, crate::api::schema::ThreadState::Failed);
        assert_eq!(indexed[0].agent_status, None);

        let opened = fixture.request("thread.open", json!({"thread_id": "t1"}));
        let output_popup = fixture
            .app
            .state
            .popup_pane
            .as_ref()
            .map(|popup| popup.thread);
        let shows_thread = fixture.app.popup_shows_thread();
        let reopened = fixture.request("thread.open", json!({"thread_id": "t1"}));
        let unknown = fixture.request("thread.open", json!({"thread_id": "t7"}));

        assert!(opened.get("error").is_none(), "{opened}");
        assert_eq!(
            output_popup,
            Some(false),
            "the output runs in its own popup"
        );
        assert!(shows_thread, "the output popup is a thread popup");
        assert!(reopened.get("error").is_none(), "{reopened}");
        assert_eq!(unknown["error"]["code"], "thread_not_found", "{unknown}");
    }

    #[tokio::test]
    async fn the_thread_index_follows_the_registry_newest_first() {
        let mut fixture = Fixture::new("index");
        let (ws_idx, state_dir) = fixture.workspace("projeto");
        assert!(fixture.app.workspace_thread_infos(ws_idx).is_empty());
        fixture.thread(ws_idx, &state_dir);
        fixture.thread(ws_idx, &state_dir);
        fixture.thread(ws_idx, &state_dir);

        let ids: Vec<_> = fixture
            .app
            .workspace_thread_infos(ws_idx)
            .into_iter()
            .map(|thread| thread.id)
            .collect();

        assert_eq!(ids, ["t3", "t2", "t1"]);
    }

    #[tokio::test]
    async fn a_done_thread_that_did_not_post_posts_its_last_reply_as_its_agent() {
        let mut fixture = Fixture::new("capture");
        let (ws_idx, state_dir, _) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        fixture.transcript("one-turn");

        fixture.finish_turn(pane_id);

        let messages = Fixture::messages(&state_dir);
        assert_eq!(messages.len(), 2, "{messages:?}");
        let captured = &messages[1];
        assert_eq!(captured.author.kind, AuthorKind::Agent);
        assert_eq!(captured.author.id, "chief");
        assert_eq!(captured.origin_thread_id.as_deref(), Some("t1"));
        assert!(captured.captured);
        // Byte for byte the last text block of the transcript, no prompt echo.
        assert_eq!(captured.body.as_bytes(), b"pronto, linha 1\nlinha 2");
        let read = fixture.request("channel.read", json!({"channel": "geral"}));
        assert_eq!(read["result"]["messages"][1]["captured"], true, "{read}");
        assert_eq!(
            read["result"]["messages"][0].get("captured"),
            None,
            "{read}"
        );
    }

    #[tokio::test]
    async fn a_thread_that_posted_gets_no_capture() {
        let mut fixture = Fixture::new("capture-posted");
        let (ws_idx, state_dir, workspace_id) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        fixture.transcript("one-turn");
        let token = fixture.app.running_threads[&pane_id].token.clone();

        let posted = fixture.thread_post(&workspace_id, &token);
        fixture.finish_turn(pane_id);

        assert!(posted.get("error").is_none(), "{posted}");
        let messages = Fixture::messages(&state_dir);
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert_eq!(messages[1].body, "postei");
        assert!(!messages[1].captured);
    }

    // #20: only a human message without a mention goes to the default
    // agent; the post of an agent there would loop back to itself.
    #[tokio::test]
    async fn an_agent_post_without_a_mention_does_not_reach_the_default_agent() {
        let mut fixture = Fixture::new("default-agent-agent-post");
        let (ws_idx, state_dir, workspace_id) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        std::fs::write(
            state_dir.join("channels/geral/channel.toml"),
            "default_agent = \"chief\"\n",
        )
        .unwrap();
        let token = fixture.app.running_threads[&pane_id].token.clone();

        let posted = fixture.thread_post(&workspace_id, &token);

        assert!(posted.get("error").is_none(), "{posted}");
        assert_eq!(Fixture::records(&state_dir).len(), 1);
        assert!(threads::registry(&state_dir)
            .latest_pending_mention("t1")
            .unwrap()
            .is_none());
        assert_eq!(fixture.app.running_threads.len(), 1);
    }

    #[tokio::test]
    async fn a_post_after_the_idle_adds_no_second_message() {
        let mut fixture = Fixture::new("capture-late");
        let (ws_idx, state_dir, workspace_id) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        fixture.transcript("one-turn");
        let token = fixture.app.running_threads[&pane_id].token.clone();

        fixture.finish_turn(pane_id);
        let late = fixture.thread_post(&workspace_id, &token);

        assert_eq!(late["error"]["code"], "invalid_thread_credential", "{late}");
        let messages = Fixture::messages(&state_dir);
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(messages[1].captured);
    }

    #[tokio::test]
    async fn a_failed_thread_or_a_turn_with_only_tool_calls_posts_nothing() {
        let mut fixture = Fixture::new("capture-none");
        let (ws_idx, state_dir, _) = fixture.channel_workspace();
        let failed = fixture.thread(ws_idx, &state_dir);
        fixture.transcript("one-turn");
        let public_pane_id = fixture.public_pane_id(failed);
        fixture.request("pane.close", json!({"pane_id": public_pane_id}));
        let tool_only = fixture.thread(ws_idx, &state_dir);
        fixture.transcript("tool-calls-only");
        // A screen reply must not replace a transcript turn without text.
        let terminal_id = &fixture.app.running_threads[&tool_only].terminal_id;
        fixture
            .app
            .terminal_runtimes
            .get(terminal_id)
            .unwrap()
            .test_process_pty_bytes(
                format!("{}\r\nresposta da tela\r\n", adapter::PROMPT_LAST_LINE).as_bytes(),
            );

        fixture.finish_turn(tool_only);

        let authors: Vec<AuthorKind> = Fixture::messages(&state_dir)
            .iter()
            .map(|message| message.author.kind)
            .collect();
        // The failed thread says so as the Regents; no thread reply is posted.
        assert_eq!(authors, [AuthorKind::Human, AuthorKind::System]);
    }

    #[tokio::test]
    async fn an_interrupted_thread_posts_nothing() {
        let mut fixture = Fixture::new("capture-interrupted");
        let (ws_idx, state_dir, _) = fixture.channel_workspace();
        fixture.thread(ws_idx, &state_dir);
        fixture.transcript("one-turn");

        fixture.app.interrupt_running_threads();

        assert_eq!(
            Fixture::records(&state_dir)[0].state,
            ThreadState::Interrupted
        );
        let messages = Fixture::messages(&state_dir);
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert_eq!(messages[1].author.kind, AuthorKind::System);
        assert_eq!(
            messages[1].body,
            format!("a thread de @chief foi interrompida: {SERVER_HANDOFF}")
        );
        assert_eq!(messages[1].origin_thread_id.as_deref(), Some("t1"));
    }

    #[tokio::test]
    async fn a_mention_in_a_captured_reply_opens_no_thread() {
        let mut fixture = Fixture::new("capture-mention");
        let (ws_idx, state_dir, _) = fixture.channel_workspace();
        std::fs::write(
            state_dir.join("agents").join("reviewer.md"),
            "+++\nname = \"reviewer\"\ncli = \"claude\"\n+++\n",
        )
        .unwrap();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        fixture.transcript("two-turns");

        fixture.finish_turn(pane_id);

        let messages = Fixture::messages(&state_dir);
        assert_eq!(messages[1].body, "segundo turno @reviewer");
        assert!(messages[1].mentions.is_empty());
        assert!(fixture.app.running_threads.is_empty());
        assert_eq!(Fixture::records(&state_dir).len(), 1);
    }

    /// `capture_key` of each captured message of `geral`, in posting order.
    fn capture_keys(state_dir: &Path) -> Vec<String> {
        let path = state_dir
            .join("channels")
            .join("geral")
            .join("channel.sqlite");
        let connection = rusqlite::Connection::open(path).unwrap();
        let mut statement = connection
            .prepare("SELECT capture_key FROM messages WHERE capture_key IS NOT NULL ORDER BY id")
            .unwrap();
        let keys = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        keys
    }

    // Characterization of the first turn (#14): the capture key of a
    // transcript reply is the transcript turn.
    #[tokio::test]
    async fn the_capture_key_of_a_transcript_reply_is_its_transcript_turn() {
        let mut fixture = Fixture::new("capture-key-transcript");
        let (ws_idx, state_dir, _) = fixture.channel_workspace();
        let first = fixture.thread(ws_idx, &state_dir);
        fixture.transcript("one-turn");
        fixture.finish_turn(first);
        let second = fixture.thread(ws_idx, &state_dir);
        fixture.transcript("two-turns");

        fixture.finish_turn(second);

        assert_eq!(capture_keys(&state_dir), ["t1#0", "t2#1"]);
    }

    // Characterization of the first turn (#14): without a transcript, the
    // screen reply after the last prompt echo is turn 0.
    #[tokio::test]
    async fn without_a_transcript_the_screen_reply_is_captured_as_turn_zero() {
        let mut fixture = Fixture::new("capture-key-screen");
        let (ws_idx, state_dir, _) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        let terminal_id = &fixture.app.running_threads[&pane_id].terminal_id;
        fixture
            .app
            .terminal_runtimes
            .get(terminal_id)
            .unwrap()
            .test_process_pty_bytes(
                format!("{}\r\nresposta da tela\r\n", adapter::PROMPT_LAST_LINE).as_bytes(),
            );

        fixture.finish_turn(pane_id);

        let messages = Fixture::messages(&state_dir);
        assert_eq!(messages[1].body, "resposta da tela");
        assert_eq!(messages[1].origin_thread_id.as_deref(), Some("t1"));
        assert_eq!(capture_keys(&state_dir), ["t1#0"]);
    }

    // Threaded replies (#14). Each test drives `channel.post` with
    // `reply_to`; the fake CLI prefix keeps the resumed command line as its
    // arguments, so no test starts claude.

    const TURN_ZERO_REPLY: &str = "pronto, linha 1\nlinha 2";

    impl Fixture {
        /// A done thread `t1` whose turn 0 reply, message 2, was captured
        /// from its transcript.
        fn done_thread(&mut self) -> (usize, PathBuf, String) {
            let (ws_idx, state_dir, workspace_id) = self.channel_workspace();
            let pane_id = self.thread(ws_idx, &state_dir);
            self.transcript("one-turn");
            self.finish_turn(pane_id);
            let messages = Self::messages(&state_dir);
            assert_eq!(messages[1].id, 2);
            assert_eq!(messages[1].origin_thread_id.as_deref(), Some("t1"));
            assert_eq!(Self::records(&state_dir)[0].state, ThreadState::Done);
            (ws_idx, state_dir, workspace_id)
        }

        /// A human post of `body` that answers the message `reply_to`; its
        /// message ID.
        fn reply(&mut self, workspace_id: &str, reply_to: u64, body: &str) -> u64 {
            let posted = self.request(
                "channel.post",
                json!({"workspace_id": workspace_id, "channel": "geral", "body": body,
                       "reply_to": reply_to}),
            );
            assert!(posted.get("error").is_none(), "{posted}");
            self.app.state.assert_invariants_for_test();
            posted["result"]["message"]["id"].as_u64().unwrap()
        }

        /// The pane of the running thread `thread_id`.
        fn running_pane(&self, thread_id: &str) -> PaneId {
            self.app
                .running_threads
                .iter()
                .find(|(_, thread)| thread.thread_id == thread_id)
                .map(|(&pane_id, _)| pane_id)
                .unwrap_or_else(|| panic!("{thread_id} is not running"))
        }

        /// The thread command line that the pane of `thread_id` runs, without
        /// the fake CLI prefix.
        fn running_argv(&self, thread_id: &str) -> Vec<String> {
            let pane_id = self.running_pane(thread_id);
            let terminal_id = &self.app.running_threads[&pane_id].terminal_id;
            let argv = self.app.state.terminals[terminal_id]
                .launch_argv
                .clone()
                .unwrap();
            let prefix = self.app.test_thread_prefix.as_ref().map_or(0, Vec::len);
            argv[prefix..].to_vec()
        }

        fn resumed_events(&self) -> Vec<EventData> {
            self.app
                .event_hub
                .events_after(0)
                .into_iter()
                .filter(|(_, event)| event.event == EventKind::ThreadResumed)
                .map(|(_, event)| event.data)
                .collect()
        }

        fn agent_file(state_dir: &Path, front_matter: &str) {
            std::fs::write(
                state_dir.join("agents").join("chief-of-staff.md"),
                format!("+++\n{front_matter}\n+++\nVocê é o Chief of Staff.\n"),
            )
            .unwrap();
        }

        fn sql(state_dir: &Path, statement: &str) {
            rusqlite::Connection::open(state_dir.join("threads.sqlite"))
                .unwrap()
                .execute_batch(statement)
                .unwrap();
        }
    }

    /// Asserts that `reply` resumed nothing and said `refusal` in the
    /// channel.
    fn assert_refused(fixture: &Fixture, state_dir: &Path, refusal: &str) {
        assert_eq!(
            Fixture::system_bodies(state_dir).last().map(String::as_str),
            Some(refusal)
        );
        let records = Fixture::records(state_dir);
        assert_eq!(records.len(), 1, "no new thread: {records:?}");
        assert_eq!(records[0].turn, 0);
        assert!(fixture.resumed_events().is_empty());
        let system = Fixture::messages(state_dir).pop().unwrap();
        assert_eq!(system.origin_thread_id.as_deref(), Some("t1"));
        assert!(system.mentions.is_empty(), "a refusal opens no thread");
    }

    // AC1: same thread ID, the session resumed by the adapter, no new thread.
    #[tokio::test]
    async fn a_reply_to_a_done_thread_resumes_the_same_thread_and_session() {
        let mut fixture = Fixture::new("resume");
        let (ws_idx, state_dir, workspace_id) = fixture.done_thread();

        let reply = fixture.reply(&workspace_id, 2, "e o resto?");

        let records = Fixture::records(&state_dir);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].id, "t1");
        assert_eq!(records[0].state, ThreadState::Active);
        assert_eq!(records[0].turn, 1);
        assert_eq!(records[0].turn_message_id, Some(reply));
        assert_eq!(records[0].session_id.as_deref(), Some("sid"));
        let argv = fixture.running_argv("t1");
        assert_eq!(argv[..3], ["claude", "--resume", "sid"], "{argv:?}");
        let prompt = argv.last().unwrap();
        assert!(prompt.contains("e o resto?"), "{prompt}");
        assert!(
            !prompt.contains("pergunta"),
            "only the new messages: {prompt}"
        );
        assert!(!prompt.contains(TURN_ZERO_REPLY), "{prompt}");
        assert_eq!(
            fixture.resumed_events(),
            [EventData::ThreadResumed {
                workspace_id: workspace_id.clone(),
                thread_id: "t1".into(),
                turn: 1,
                message_id: reply,
            }]
        );
        let order: Vec<EventKind> = fixture
            .app
            .event_hub
            .events_after(0)
            .into_iter()
            .map(|(_, event)| event.event)
            .filter(|kind| {
                matches!(
                    kind,
                    EventKind::ChannelMessagePosted | EventKind::ThreadResumed
                )
            })
            .collect();
        assert_eq!(
            order[order.len() - 2..],
            [EventKind::ChannelMessagePosted, EventKind::ThreadResumed],
            "the reply comes before the resume it causes"
        );
        let listed = fixture.request("thread.list", json!({"workspace_id": workspace_id}));
        assert_eq!(listed["result"]["threads"][0]["turn"], 1, "{listed}");
        assert_eq!(
            listed["result"]["threads"][0]["state"], "active",
            "{listed}"
        );
        assert_eq!(fixture.app.workspace_thread_infos(ws_idx)[0].turn, 1);
        assert!(Fixture::system_bodies(&state_dir).is_empty());
    }

    // The turn 1 reply posts once, after the reply; turn 0 is not posted
    // again.
    #[tokio::test]
    async fn the_resumed_turn_posts_its_own_reply_once() {
        let mut fixture = Fixture::new("resume-capture");
        let (_, state_dir, workspace_id) = fixture.done_thread();
        let reply = fixture.reply(&workspace_id, 2, "e o resto?");
        let pane_id = fixture.running_pane("t1");
        fixture.transcript("two-turns");

        fixture.finish_turn(pane_id);

        let messages = Fixture::messages(&state_dir);
        let bodies: Vec<&str> = messages
            .iter()
            .map(|message| message.body.as_str())
            .collect();
        assert_eq!(
            bodies,
            [
                "pergunta",
                TURN_ZERO_REPLY,
                "e o resto?",
                "segundo turno @reviewer"
            ]
        );
        assert!(messages[3].id > reply);
        assert_eq!(capture_keys(&state_dir), ["t1#0", "t1#1"]);
        assert_eq!(Fixture::records(&state_dir)[0].state, ThreadState::Done);
        assert_eq!(Fixture::records(&state_dir).len(), 1);
    }

    #[tokio::test]
    async fn a_resumed_turn_whose_transcript_has_no_new_turn_posts_nothing_again() {
        let mut fixture = Fixture::new("resume-stale");
        let (_, state_dir, workspace_id) = fixture.done_thread();
        fixture.reply(&workspace_id, 2, "e o resto?");
        let pane_id = fixture.running_pane("t1");

        // The transcript still ends with turn 0.
        fixture.finish_turn(pane_id);

        let replies = Fixture::messages(&state_dir)
            .iter()
            .filter(|message| message.body == TURN_ZERO_REPLY)
            .count();
        assert_eq!(replies, 1);
        assert_eq!(capture_keys(&state_dir), ["t1#0"]);
    }

    #[tokio::test]
    async fn without_a_transcript_the_resumed_screen_reply_has_the_registry_turn() {
        let mut fixture = Fixture::new("resume-screen");
        let (_, state_dir, workspace_id) = fixture.done_thread();
        fixture.reply(&workspace_id, 2, "e o resto?");
        let pane_id = fixture.running_pane("t1");
        std::fs::remove_dir_all(fixture.base.0.join("claude")).unwrap();
        let terminal_id = &fixture.app.running_threads[&pane_id].terminal_id;
        // claude 2.1.332 shows the old turn and its prompt echo on resume.
        let screen = format!(
            "{last}\r\nresposta antiga\r\n{last}\r\nresposta nova\r\n",
            last = adapter::PROMPT_LAST_LINE
        );
        fixture
            .app
            .terminal_runtimes
            .get(terminal_id)
            .unwrap()
            .test_process_pty_bytes(screen.as_bytes());

        fixture.finish_turn(pane_id);

        let last = Fixture::messages(&state_dir).pop().unwrap();
        assert_eq!(last.body, "resposta nova");
        assert_eq!(capture_keys(&state_dir), ["t1#0", "t1#1"]);
    }

    // AC2: after the resume, a loose mention opens a new thread.
    #[tokio::test]
    async fn a_loose_mention_after_a_resume_opens_a_new_thread() {
        let mut fixture = Fixture::new("resume-then-mention");
        let (_, state_dir, workspace_id) = fixture.done_thread();
        fixture.reply(&workspace_id, 2, "e o resto?");
        // While the resumed turn runs, the mention would wait for t1 (#17).
        fixture.finish_turn(fixture.running_pane("t1"));

        let posted = fixture.request(
            "channel.post",
            json!({"workspace_id": workspace_id, "channel": "geral", "body": "@chief outra coisa"}),
        );

        assert!(posted.get("error").is_none(), "{posted}");
        fixture.app.state.assert_invariants_for_test();
        let ids: Vec<String> = Fixture::records(&state_dir)
            .into_iter()
            .map(|record| record.id)
            .collect();
        assert_eq!(ids, ["t1", "t2"]);
        assert_eq!(fixture.running_argv("t2")[1], "--session-id");
    }

    // AC3: a reply to a human message resumes no thread and routes normally.
    #[tokio::test]
    async fn a_reply_to_a_human_message_follows_the_normal_routing() {
        let mut fixture = Fixture::new("reply-human");
        let (_, state_dir, workspace_id) = fixture.done_thread();

        fixture.reply(&workspace_id, 1, "sem menção");
        assert_eq!(Fixture::records(&state_dir).len(), 1);
        assert_eq!(Fixture::records(&state_dir)[0].state, ThreadState::Done);
        assert!(fixture.app.running_threads.is_empty());

        fixture.reply(&workspace_id, 1, "@chief com menção");
        let records = Fixture::records(&state_dir);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].state, ThreadState::Done, "t1 stays done");
        assert_eq!(records[1].state, ThreadState::Active);
        assert!(fixture.resumed_events().is_empty());
        assert!(Fixture::system_bodies(&state_dir).is_empty());
    }

    // Table: a reply to a reply. A reply to the human reply routes normally;
    // a reply to the agent reply of turn 1 resumes turn 2.
    #[tokio::test]
    async fn a_reply_to_a_human_reply_routes_normally_and_to_an_agent_reply_resumes_again() {
        let mut fixture = Fixture::new("reply-chain");
        let (_, state_dir, workspace_id) = fixture.done_thread();
        let first = fixture.reply(&workspace_id, 2, "e o resto?");
        fixture.transcript("two-turns");
        fixture.finish_turn(fixture.running_pane("t1"));
        let turn_one = Fixture::messages(&state_dir).pop().unwrap();
        assert_eq!(turn_one.origin_thread_id.as_deref(), Some("t1"));

        fixture.reply(&workspace_id, first, "complemento");
        assert_eq!(Fixture::records(&state_dir)[0].state, ThreadState::Done);

        let second = fixture.reply(&workspace_id, turn_one.id, "e agora?");
        let record = &Fixture::records(&state_dir)[0];
        assert_eq!(record.state, ThreadState::Active);
        assert_eq!(record.turn, 2);
        assert_eq!(record.turn_message_id, Some(second));
        let prompt = fixture.running_argv("t1").pop().unwrap();
        assert!(prompt.contains("complemento"), "new since turn 1: {prompt}");
        assert!(!prompt.contains("e o resto?"), "turn 1 saw it: {prompt}");
        assert!(
            !prompt.contains("segundo turno"),
            "a post of the thread: {prompt}"
        );
        assert_eq!(Fixture::records(&state_dir).len(), 1);
    }

    // Table: a reply to a system message routes normally.
    #[tokio::test]
    async fn a_reply_to_a_system_message_resumes_nothing() {
        let mut fixture = Fixture::new("reply-system");
        let (ws_idx, state_dir, workspace_id) = fixture.done_thread();
        fixture.app.post_system_message(
            Some(ws_idx),
            &state_dir,
            "geral",
            Some("t1"),
            "aviso".into(),
        );

        fixture.reply(&workspace_id, 3, "ok");

        assert_eq!(Fixture::records(&state_dir)[0].state, ThreadState::Done);
        assert_eq!(Fixture::system_bodies(&state_dir), ["aviso"]);
        assert!(fixture.resumed_events().is_empty());
    }

    // Table: a reply that mentions the answered agent and another one.
    #[tokio::test]
    async fn a_reply_that_mentions_agents_resumes_its_thread_and_opens_the_others() {
        let mut fixture = Fixture::new("reply-mentions");
        let (_, state_dir, workspace_id) = fixture.done_thread();
        std::fs::write(
            state_dir.join("agents").join("reviewer.md"),
            "+++\nname = \"reviewer\"\ncli = \"claude\"\n+++\n",
        )
        .unwrap();

        fixture.reply(&workspace_id, 2, "@chief e @reviewer, vejam");

        let records = Fixture::records(&state_dir);
        let threads: Vec<(&str, &str, u32)> = records
            .iter()
            .map(|record| (record.id.as_str(), record.agent.as_str(), record.turn))
            .collect();
        assert_eq!(threads, [("t1", "chief", 1), ("t2", "reviewer", 0)]);
    }

    // Table: Active (and the concurrent loser).
    #[tokio::test]
    async fn a_reply_to_an_active_thread_stays_in_the_channel() {
        let mut fixture = Fixture::new("reply-active");
        let (ws_idx, state_dir, workspace_id) = fixture.channel_workspace();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        let token = fixture.app.running_threads[&pane_id].token.clone();
        fixture.thread_post(&workspace_id, &token);

        fixture.reply(&workspace_id, 2, "e o resto?");

        assert_refused(
            &fixture,
            &state_dir,
            "@chief ainda está na thread t1; a resposta fica no canal",
        );
        assert_eq!(fixture.app.running_threads.len(), 1);
    }

    // Table: two replies, one resume; the second says the thread runs.
    #[tokio::test]
    async fn two_replies_to_a_done_thread_resume_it_once() {
        let mut fixture = Fixture::new("reply-twice");
        let (_, state_dir, workspace_id) = fixture.done_thread();

        fixture.reply(&workspace_id, 2, "primeira");
        fixture.reply(&workspace_id, 2, "segunda");

        let records = Fixture::records(&state_dir);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].turn, 1);
        assert_eq!(fixture.app.running_threads.len(), 1);
        assert_eq!(fixture.resumed_events().len(), 1);
        assert_eq!(
            Fixture::system_bodies(&state_dir),
            ["@chief ainda está na thread t1; a resposta fica no canal"]
        );
    }

    // Table: Queued, Failed and Unknown. Since #19 a reply resumes an
    // interrupted thread (critério 19.5).
    #[tokio::test]
    async fn a_reply_to_a_thread_that_is_not_done_does_not_resume_it() {
        let new_thread = "mencione @chief para abrir uma thread nova";
        let cases = [
            (
                "queued",
                "@chief ainda está na thread t1; a resposta fica no canal".to_owned(),
            ),
            (
                "failed",
                format!("a thread t1 de @chief falhou e não é retomada; {new_thread}"),
            ),
            (
                "paused",
                "a thread t1 de @chief tem um estado desconhecido e não é retomada".to_owned(),
            ),
        ];
        for (state, refusal) in cases {
            let mut fixture = Fixture::new(&format!("reply-{state}"));
            let (_, state_dir, workspace_id) = fixture.done_thread();
            Fixture::sql(&state_dir, &format!("UPDATE threads SET state = '{state}'"));

            fixture.reply(&workspace_id, 2, "e o resto?");

            assert_refused(&fixture, &state_dir, &refusal);
            assert!(fixture.app.running_threads.is_empty(), "{state}");
        }
    }

    // Table: the agent was removed, its CLI changed or has no adapter.
    #[tokio::test]
    async fn a_reply_to_a_thread_whose_agent_cannot_resume_it_says_why() {
        let cases = [
            (None, "@chief não é mais um agente deste workspace; a thread t1 não é retomada"),
            (
                Some("name = \"chief\"\ncli = \"codex\""),
                "a thread t1 de @chief não foi retomada: the agent CLI changed after the thread started",
            ),
        ];
        for (index, (front_matter, refusal)) in cases.into_iter().enumerate() {
            let mut fixture = Fixture::new(&format!("reply-agent-{index}"));
            let (_, state_dir, workspace_id) = fixture.done_thread();
            match front_matter {
                Some(front_matter) => Fixture::agent_file(&state_dir, front_matter),
                None => std::fs::remove_file(state_dir.join("agents").join("chief-of-staff.md"))
                    .unwrap(),
            }

            fixture.reply(&workspace_id, 2, "e o resto?");

            assert_refused(&fixture, &state_dir, refusal);
        }
    }

    // #22: a codex thread resumes only a session with a rollout.
    #[tokio::test]
    async fn a_reply_to_a_codex_thread_without_its_rollout_says_so() {
        let mut fixture = Fixture::new("reply-codex-no-rollout");
        let (_, state_dir, workspace_id) = fixture.done_thread();
        Fixture::sql(&state_dir, "UPDATE threads SET cli = 'codex'");
        Fixture::agent_file(&state_dir, "name = \"chief\"\ncli = \"codex\"");

        fixture.reply(&workspace_id, 2, "e o resto?");

        assert_refused(
            &fixture,
            &state_dir,
            "a thread t1 de @chief não foi retomada: the CLI session has no transcript",
        );
    }

    // Table: the transcript is gone, or the thread has no session.
    #[tokio::test]
    async fn a_reply_to_a_thread_without_a_transcript_says_so() {
        for (index, fault) in ["transcript", "session"].into_iter().enumerate() {
            let mut fixture = Fixture::new(&format!("reply-no-session-{index}"));
            let (_, state_dir, workspace_id) = fixture.done_thread();
            match fault {
                "transcript" => std::fs::remove_dir_all(fixture.base.0.join("claude")).unwrap(),
                _ => Fixture::sql(&state_dir, "UPDATE threads SET session_id = NULL"),
            }

            fixture.reply(&workspace_id, 2, "e o resto?");

            assert_refused(
                &fixture,
                &state_dir,
                "a thread t1 de @chief não foi retomada: the CLI session has no transcript",
            );
        }
    }

    // Table: a worktree thread without its worktree (#24), or one of an
    // unknown isolation.
    #[tokio::test]
    async fn a_reply_to_a_thread_without_its_worktree_does_not_resume_it() {
        let cases = [
            ("'worktree'", "its worktree is gone"),
            ("NULL", "the thread isolation is unknown"),
        ];
        for (index, (isolation, reason)) in cases.into_iter().enumerate() {
            let mut fixture = Fixture::new(&format!("reply-worktree-{index}"));
            let (_, state_dir, workspace_id) = fixture.done_thread();
            Fixture::sql(
                &state_dir,
                &format!("UPDATE threads SET isolation = {isolation}"),
            );

            fixture.reply(&workspace_id, 2, "e o resto?");

            assert_refused(
                &fixture,
                &state_dir,
                &format!("a thread t1 de @chief não foi retomada: {reason}"),
            );
        }
    }

    // A refused reply that mentions the agent of an ended thread opens a
    // new thread, as the refusal says.
    #[tokio::test]
    async fn a_mention_in_a_reply_to_an_ended_thread_opens_a_new_thread() {
        let mut fixture = Fixture::new("reply-failed-mention");
        let (_, state_dir, workspace_id) = fixture.done_thread();
        Fixture::sql(&state_dir, "UPDATE threads SET state = 'failed'");

        fixture.reply(&workspace_id, 2, "@chief tenta de novo");

        let records = Fixture::records(&state_dir);
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(records[0].state, ThreadState::Failed);
        assert_eq!((records[1].id.as_str(), records[1].turn), ("t2", 0));
        assert_eq!(fixture.running_argv("t2")[1], "--session-id");
    }

    // Message IDs are per channel: a reply in another channel than the one
    // of the thread does not resume it.
    #[tokio::test]
    async fn a_reply_in_another_channel_than_the_thread_does_not_resume_it() {
        let mut fixture = Fixture::new("reply-other-channel");
        let (ws_idx, state_dir, workspace_id) = fixture.channel_workspace();
        fixture.request(
            "channel.create",
            json!({"workspace_id": workspace_id, "channel": "dev"}),
        );
        let pane_id = fixture.thread(ws_idx, &state_dir);
        let token = fixture.app.running_threads[&pane_id].token.clone();
        let posted = fixture.request(
            "channel.post",
            json!({"workspace_id": workspace_id, "channel": "dev", "body": "em dev",
                   "origin_thread_id": "t1", "thread_token": token}),
        );
        assert_eq!(posted["result"]["message"]["id"], 1, "{posted}");
        fixture.finish_turn(pane_id);

        let replied = fixture.request(
            "channel.post",
            json!({"workspace_id": workspace_id, "channel": "dev", "body": "e o resto?",
                   "reply_to": 1}),
        );

        assert!(replied.get("error").is_none(), "{replied}");
        fixture.app.state.assert_invariants_for_test();
        assert_eq!(Fixture::records(&state_dir)[0].state, ThreadState::Done);
        assert_eq!(Fixture::records(&state_dir)[0].turn, 0);
        let dev = channel::open(&state_dir, "dev")
            .unwrap()
            .read(ReadRange::default())
            .unwrap();
        assert_eq!(
            dev.last().map(|message| message.body.as_str()),
            Some(
                "a thread t1 de @chief não foi retomada: the thread belongs to #geral; reply there"
            )
        );
    }

    // Table: the resumed CLI does not start; the thread stays resumable.
    #[tokio::test]
    async fn a_resume_whose_cli_cannot_start_leaves_the_thread_done() {
        let mut fixture = Fixture::new("reply-spawn-fails");
        let (_, state_dir, workspace_id) = fixture.done_thread();
        let prefix = fixture
            .app
            .test_thread_prefix
            .replace(vec!["regents-fake-cli-not-in-path".into()]);

        fixture.reply(&workspace_id, 2, "primeira");

        let refusal = Fixture::system_bodies(&state_dir).pop().unwrap();
        assert!(
            refusal.starts_with(
                "a thread t1 de @chief não foi retomada: cannot start regents-fake-cli-not-in-path"
            ),
            "{refusal}"
        );
        let record = &Fixture::records(&state_dir)[0];
        assert_eq!(record.state, ThreadState::Done);
        assert_eq!((record.turn, record.turn_message_id), (0, Some(1)));
        assert!(fixture.app.running_threads.is_empty());
        assert!(fixture.resumed_events().is_empty());

        fixture.app.test_thread_prefix = prefix;
        fixture.reply(&workspace_id, 2, "segunda");

        assert_eq!(Fixture::records(&state_dir)[0].turn, 1);
        let prompt = fixture.running_argv("t1").pop().unwrap();
        assert!(
            prompt.contains("primeira"),
            "the failed reply is new: {prompt}"
        );
    }

    // Table: the answered message names a thread that the registry lacks.
    #[tokio::test]
    async fn a_reply_to_a_message_of_an_unknown_thread_says_so() {
        let mut fixture = Fixture::new("reply-unknown-thread");
        let (_, state_dir, workspace_id) = fixture.done_thread();
        channel::open(&state_dir, "geral")
            .unwrap()
            .post(
                NewMessage {
                    author: Author {
                        kind: AuthorKind::Agent,
                        id: "chief".into(),
                    },
                    body: "de outra thread".into(),
                    reply_to: None,
                    origin_thread_id: Some("t9".into()),
                    mentions: Vec::new(),
                },
                time::OffsetDateTime::now_utc(),
            )
            .unwrap();

        fixture.reply(&workspace_id, 3, "e o resto?");

        let system = Fixture::messages(&state_dir).pop().unwrap();
        assert_eq!(system.body, "a thread t9 não existe neste workspace");
        assert_eq!(system.origin_thread_id, None, "no link to a missing thread");
        assert_eq!(Fixture::records(&state_dir)[0].state, ThreadState::Done);
    }

    // Table: a resume takes the same queue as a mention (#16), and keeps
    // the delegation depth.
    #[tokio::test]
    async fn a_resume_waits_in_the_queue_and_keeps_the_depth() {
        let mut fixture = Fixture::new("reply-limit-depth");
        let (ws_idx, state_dir, workspace_id) = fixture.done_thread();
        Fixture::set_limit(&state_dir, 1);
        let holder = fixture.thread(ws_idx, &state_dir);
        Fixture::sql(&state_dir, "UPDATE threads SET depth = 2 WHERE id = 1");

        let reply = fixture.reply(&workspace_id, 2, "e o resto?");

        let record = &Fixture::records(&state_dir)[0];
        assert_eq!(record.state, ThreadState::Queued);
        assert_eq!((record.turn, record.queue_position), (0, Some(1)));
        assert_eq!(fixture.app.running_threads.len(), 1);
        assert!(fixture.resumed_events().is_empty(), "no turn started yet");
        assert!(Fixture::system_bodies(&state_dir).is_empty());

        fixture.finish_turn(holder);

        let record = &Fixture::records(&state_dir)[0];
        assert_eq!(record.state, ThreadState::Active);
        assert_eq!((record.turn, record.turn_message_id), (1, Some(reply)));
        assert_eq!(record.depth, 2);
        assert_eq!(
            fixture.running_argv("t1")[..3],
            ["claude", "--resume", "sid"]
        );
        let prompt = fixture.running_argv("t1").pop().unwrap();
        assert!(prompt.contains("e o resto?"), "{prompt}");
        assert_eq!(
            fixture.resumed_events(),
            [EventData::ThreadResumed {
                workspace_id,
                thread_id: "t1".into(),
                turn: 1,
                message_id: reply,
            }]
        );
        fixture.assert_queue_invariants(&state_dir, 1);
    }

    // Table: a resume while the agent has another queued thread in the
    // channel; at most one queued thread per agent and channel.
    #[tokio::test]
    async fn a_resume_is_refused_while_its_agent_has_a_queued_thread_in_the_channel() {
        let mut fixture = Fixture::new("reply-pair-queued");
        let (ws_idx, state_dir, workspace_id) = fixture.done_thread();
        Fixture::set_limit(&state_dir, 1);
        fixture.thread(ws_idx, &state_dir);
        // The first mention waits for the active t2 (#17); the next queues.
        fixture.mention(&workspace_id, "geral", "@chief antes");
        fixture.mention(&workspace_id, "geral", "@chief outra coisa");
        assert_eq!(Fixture::records(&state_dir)[2].state, ThreadState::Queued);

        fixture.reply(&workspace_id, 2, "e o resto?");

        let records = Fixture::records(&state_dir);
        assert_eq!(records.len(), 3);
        assert_eq!((records[0].state, records[0].turn), (ThreadState::Done, 0));
        assert_eq!(
            Fixture::system_bodies(&state_dir)
                .last()
                .map(String::as_str),
            Some("@chief já tem a thread t3 na fila; a resposta fica no canal")
        );
        fixture.assert_queue_invariants(&state_dir, 1);
    }

    // Table: a queued resume whose CLI cannot start is done again in its
    // previous turn, and the next queued thread starts.
    #[tokio::test]
    async fn a_queued_resume_that_cannot_start_is_done_again_and_the_queue_goes_on() {
        let mut fixture = Fixture::new("reply-queued-spawn-fails");
        let (ws_idx, state_dir, workspace_id) = fixture.done_thread();
        Fixture::agent(&state_dir, "reviewer");
        Fixture::set_limit(&state_dir, 1);
        let holder = fixture.thread(ws_idx, &state_dir);
        fixture.reply(&workspace_id, 2, "e o resto?");
        fixture.mention(&workspace_id, "geral", "@reviewer veja");
        // The agent of the resume leaves before its turn leaves the queue.
        std::fs::remove_file(state_dir.join("agents").join("chief-of-staff.md")).unwrap();
        let public_pane_id = fixture.public_pane_id(holder);

        fixture.request("pane.close", json!({"pane_id": public_pane_id}));

        let records = Fixture::records(&state_dir);
        assert_eq!((records[0].state, records[0].turn), (ThreadState::Done, 0));
        assert_eq!(records[0].turn_message_id, Some(1));
        assert!(
            Fixture::system_bodies(&state_dir).contains(
                &"a thread t1 de @chief não foi retomada: @chief is no longer an agent of the workspace"
                    .to_owned()
            ),
            "{:?}",
            Fixture::system_bodies(&state_dir)
        );
        assert!(fixture.resumed_events().is_empty());
        assert_eq!(records[2].state, ThreadState::Active, "the next one starts");
        fixture.running_pane("t3");
        fixture.assert_queue_invariants(&state_dir, 1);
    }

    // Table: a reply posted by a thread resumes nothing (#18).
    #[tokio::test]
    async fn a_reply_posted_by_a_thread_resumes_nothing() {
        let mut fixture = Fixture::new("reply-from-thread");
        let (ws_idx, state_dir, workspace_id) = fixture.done_thread();
        let pane_id = fixture.thread(ws_idx, &state_dir);
        let token = fixture.app.running_threads[&pane_id].token.clone();

        let posted = fixture.request(
            "channel.post",
            json!({"workspace_id": workspace_id, "channel": "geral", "body": "de t2",
                   "reply_to": 2, "origin_thread_id": "t2", "thread_token": token}),
        );

        assert!(posted.get("error").is_none(), "{posted}");
        let records = Fixture::records(&state_dir);
        assert_eq!(records[0].state, ThreadState::Done);
        assert_eq!(records[0].turn, 0);
        assert!(Fixture::system_bodies(&state_dir).is_empty());
    }

    // Identity: with adversarial pane, tab and workspace IDs before it, the
    // resumed thread runs in the hidden panes of its own workspace.
    #[tokio::test]
    async fn a_resume_keeps_the_identity_invariants_of_an_adversarial_state() {
        let mut fixture = Fixture::new("reply-adversarial");
        fixture.app.state = crate::app::AppState::test_with_adversarial_identity_state();
        fixture.app.state.assert_invariants_for_test();
        let (ws_idx, _, workspace_id) = fixture.done_thread();
        assert_ne!(ws_idx, 0);

        fixture.reply(&workspace_id, 2, "e o resto?");

        fixture.app.state.assert_invariants_for_test();
        let pane_id = fixture.running_pane("t1");
        assert_eq!(
            fixture.app.find_pane(pane_id).map(|(index, _)| index),
            Some(ws_idx)
        );
        assert!(fixture.app.state.workspaces[ws_idx]
            .background_panes
            .contains_key(&pane_id));
        let listed = fixture.request("thread.list", json!({"workspace_id": workspace_id}));
        assert_eq!(
            listed["result"]["threads"][0]["pane_id"],
            fixture.public_pane_id(pane_id),
            "{listed}"
        );
        let events = fixture.resumed_events();
        assert!(
            matches!(&events[..], [EventData::ThreadResumed { workspace_id: id, .. }] if *id == workspace_id),
            "{events:?}"
        );
        fixture.finish_turn(pane_id);
        fixture.app.state.assert_invariants_for_test();
        assert!(fixture.app.state.workspaces[ws_idx]
            .background_panes
            .is_empty());
    }

    // The thread queue (#16). Each test drives mentions through
    // `channel.post`; the fake CLI prefix makes every thread a long sleep.

    impl Fixture {
        /// Writes `max_active_threads = limit` in `workspace.toml`.
        fn set_limit(state_dir: &Path, limit: u32) {
            let path = state_dir.join("workspace.toml");
            let text = std::fs::read_to_string(&path).unwrap();
            let line = text
                .lines()
                .find(|line| line.starts_with("max_active_threads"))
                .unwrap()
                .to_owned();
            std::fs::write(
                &path,
                text.replace(&line, &format!("max_active_threads = {limit}")),
            )
            .unwrap();
        }

        /// A claude agent `name` in the workspace.
        fn agent(state_dir: &Path, name: &str) {
            std::fs::write(
                state_dir.join("agents").join(format!("{name}.md")),
                format!("+++\nname = \"{name}\"\ncli = \"claude\"\n+++\n"),
            )
            .unwrap();
        }

        /// A human post of `body` in `channel`; its message ID.
        fn mention(&mut self, workspace_id: &str, channel: &str, body: &str) -> u64 {
            let posted = self.request(
                "channel.post",
                json!({"workspace_id": workspace_id, "channel": channel, "body": body}),
            );
            assert!(posted.get("error").is_none(), "{posted}");
            posted["result"]["message"]["id"].as_u64().unwrap()
        }

        /// IDs of the active threads, and of the queued ones in queue order.
        fn queue(state_dir: &Path) -> (Vec<String>, Vec<String>) {
            let records = Self::records(state_dir);
            let active = records
                .iter()
                .filter(|record| record.state == ThreadState::Active)
                .map(|record| record.id.clone())
                .collect();
            let mut queued: Vec<&threads::ThreadRecord> = records
                .iter()
                .filter(|record| record.state == ThreadState::Queued)
                .collect();
            queued.sort_by_key(|record| record.queue_position);
            (
                active,
                queued.iter().map(|record| record.id.clone()).collect(),
            )
        }

        /// The invariants of the queue of `state_dir` with the limit
        /// `limit`, and the identity invariants of the app.
        fn assert_queue_invariants(&self, state_dir: &Path, limit: usize) {
            self.app.state.assert_invariants_for_test();
            let records = Self::records(state_dir);
            let (active, queued) = Self::queue(state_dir);
            let mut running: Vec<String> = self
                .app
                .running_threads
                .values()
                .filter(|thread| thread.state_dir == state_dir)
                .map(|thread| thread.thread_id.clone())
                .collect();
            running.sort_by_key(|id| id[1..].parse::<u32>().unwrap());
            assert_eq!(
                running, active,
                "a pane runs each active thread, and only those"
            );
            assert!(queued.iter().all(|id| !running.contains(id)));
            let positions: Vec<Option<u32>> = records
                .iter()
                .filter(|record| record.state == ThreadState::Queued)
                .map(|record| record.queue_position)
                .collect();
            let mut sorted = positions.clone();
            sorted.sort();
            let expected: Vec<Option<u32>> = (1..=positions.len() as u32).map(Some).collect();
            assert_eq!(sorted, expected, "queue positions");
            let mut pairs: Vec<(String, Option<String>)> = records
                .iter()
                .filter(|record| record.state == ThreadState::Queued)
                .map(|record| (record.agent.clone(), record.channel.clone()))
                .collect();
            let count = pairs.len();
            pairs.sort();
            pairs.dedup();
            assert_eq!(
                pairs.len(),
                count,
                "one queued thread per agent and channel"
            );
            if !queued.is_empty() {
                assert!(active.len() >= limit, "a free slot while {queued:?} waits");
            }
        }
    }

    /// A workspace with the agents chief and reviewer, the limit `limit`,
    /// and the channel `geral`.
    fn queue_workspace(fixture: &mut Fixture, limit: u32) -> (usize, PathBuf, String) {
        let (ws_idx, state_dir, workspace_id) = fixture.channel_workspace();
        Fixture::agent(&state_dir, "reviewer");
        Fixture::set_limit(&state_dir, limit);
        (ws_idx, state_dir, workspace_id)
    }

    // AC1, AC2, AC4: with limit 1 the second mention waits, `thread.list`
    // and the index show it queued with its place, and it starts at done.
    #[tokio::test]
    async fn with_limit_one_the_second_mention_waits_and_starts_at_done() {
        let mut fixture = Fixture::new("queue-done");
        let (ws_idx, state_dir, workspace_id) = queue_workspace(&mut fixture, 1);

        fixture.mention(&workspace_id, "geral", "@chief um");
        fixture.mention(&workspace_id, "geral", "@reviewer dois");

        assert_eq!(
            Fixture::queue(&state_dir),
            (vec!["t1".into()], vec!["t2".into()])
        );
        let listed = fixture.request("thread.list", json!({"workspace_id": workspace_id}));
        assert_eq!(
            listed["result"]["threads"][1]["state"], "queued",
            "{listed}"
        );
        assert_eq!(
            listed["result"]["threads"][1]["queue_position"], 1,
            "{listed}"
        );
        assert_eq!(listed["result"]["threads"][0].get("queue_position"), None);
        let indexed = fixture.app.workspace_thread_infos(ws_idx);
        assert_eq!(indexed[0].state, crate::api::schema::ThreadState::Queued);
        assert_eq!(indexed[0].queue_position, Some(1));
        fixture.assert_queue_invariants(&state_dir, 1);

        fixture.finish_turn(fixture.running_pane("t1"));

        assert_eq!(Fixture::queue(&state_dir), (vec!["t2".into()], vec![]));
        let prompt = fixture.running_argv("t2").pop().unwrap();
        assert!(prompt.contains("@reviewer dois"), "{prompt}");
        assert_eq!(fixture.running_argv("t2")[1], "--session-id");
        fixture.assert_queue_invariants(&state_dir, 1);
    }

    // Absorption: one queued thread per agent and channel; the anchor moves,
    // the origin stays, and the prompt is made at the exit from the queue.
    #[tokio::test]
    async fn a_queued_thread_absorbs_a_new_mention_of_its_agent_in_its_channel() {
        let mut fixture = Fixture::new("queue-absorb");
        let (_, state_dir, workspace_id) = queue_workspace(&mut fixture, 1);
        fixture.request(
            "channel.create",
            json!({"workspace_id": workspace_id, "channel": "dev"}),
        );
        fixture.mention(&workspace_id, "geral", "@chief um");
        let first = fixture.mention(&workspace_id, "geral", "@reviewer primeiro");
        let second = fixture.mention(&workspace_id, "geral", "@reviewer segundo");
        fixture.mention(&workspace_id, "dev", "@reviewer em dev");

        let records = Fixture::records(&state_dir);
        assert_eq!(records.len(), 3, "{records:?}");
        assert_eq!(records[1].origin_message_id, Some(first));
        assert_eq!(records[1].queued_message_id, Some(second));
        assert_eq!(
            records[2].channel.as_deref(),
            Some("dev"),
            "another channel queues"
        );
        fixture.assert_queue_invariants(&state_dir, 1);

        fixture.finish_turn(fixture.running_pane("t1"));

        let prompt = fixture.running_argv("t2").pop().unwrap();
        assert!(prompt.contains("@reviewer segundo"), "{prompt}");
        assert!(
            prompt.contains("@reviewer primeiro"),
            "within the 20: {prompt}"
        );
        let record = &Fixture::records(&state_dir)[1];
        assert_eq!((record.turn, record.turn_message_id), (0, Some(second)));
        assert_eq!(record.origin_message_id, Some(first));
        fixture.assert_queue_invariants(&state_dir, 1);
    }

    // Known limit of the absorption shortcut: the prompt holds the 20
    // messages up to the newest mention, so an older absorbed mention can
    // fall out of it.
    #[tokio::test]
    async fn an_absorbed_older_mention_can_fall_out_of_the_prompt() {
        let mut fixture = Fixture::new("queue-absorb-limit");
        let (_, state_dir, workspace_id) = queue_workspace(&mut fixture, 1);
        fixture.mention(&workspace_id, "geral", "@chief um");
        fixture.mention(&workspace_id, "geral", "@reviewer primeiro");
        for number in 0..adapter::RECENT_MESSAGES {
            fixture.mention(&workspace_id, "geral", &format!("conversa {number}"));
        }
        fixture.mention(&workspace_id, "geral", "@reviewer segundo");

        fixture.finish_turn(fixture.running_pane("t1"));

        let prompt = fixture.running_argv("t2").pop().unwrap();
        assert!(prompt.contains("@reviewer segundo"), "{prompt}");
        assert!(!prompt.contains("@reviewer primeiro"), "{prompt}");
        assert_eq!(Fixture::records(&state_dir).len(), 2);
    }

    // Every end of a slot drains the queue: exit, close pane and detach.
    #[tokio::test]
    async fn every_end_of_an_active_thread_starts_the_next_queued_one() {
        for end in ["exit", "close", "detach", "blocked-exit"] {
            let _manifest = FakeManifest::install(&format!("queue-end-{end}"));
            let mut fixture = Fixture::new(&format!("queue-end-{end}"));
            let (_, state_dir, workspace_id) = queue_workspace(&mut fixture, 1);
            fixture.mention(&workspace_id, "geral", "@chief um");
            fixture.mention(&workspace_id, "geral", "@reviewer dois");
            let pane_id = fixture.running_pane("t1");

            match end {
                "exit" => fixture.exit(pane_id),
                "close" => {
                    let public_pane_id = fixture.public_pane_id(pane_id);
                    fixture.request("pane.close", json!({"pane_id": public_pane_id}));
                }
                "detach" => {
                    let terminal_id = fixture.app.running_threads[&pane_id].terminal_id.clone();
                    fixture
                        .app
                        .end_threads_of_detached_terminals(&[terminal_id]);
                }
                _ => {
                    // A blocked thread holds its slot until it ends.
                    fixture.show(pane_id, FAKE_BLOCKED);
                    assert_eq!(Fixture::queue(&state_dir).1, ["t2"]);
                    fixture.exit(pane_id);
                }
            }

            assert_eq!(
                Fixture::records(&state_dir)[0].state,
                ThreadState::Failed,
                "{end}"
            );
            assert_eq!(
                Fixture::queue(&state_dir),
                (vec!["t2".into()], vec![]),
                "{end}"
            );
            fixture.assert_queue_invariants(&state_dir, 1);
        }
    }

    // A queued thread that cannot start fails, says so, and the next one
    // starts in the same drain.
    #[tokio::test]
    async fn a_queued_thread_that_cannot_start_fails_and_the_next_one_starts() {
        let mut fixture = Fixture::new("queue-start-fails");
        let (_, state_dir, workspace_id) = queue_workspace(&mut fixture, 1);
        Fixture::agent(&state_dir, "ghost");
        fixture.mention(&workspace_id, "geral", "@chief um");
        fixture.mention(&workspace_id, "geral", "@ghost dois");
        fixture.mention(&workspace_id, "geral", "@reviewer três");
        std::fs::remove_file(state_dir.join("agents").join("ghost.md")).unwrap();

        fixture.finish_turn(fixture.running_pane("t1"));

        let records = Fixture::records(&state_dir);
        assert_eq!(records[1].state, ThreadState::Failed);
        assert_eq!(
            records[1].end_reason.as_deref(),
            Some("@ghost is no longer an agent of the workspace")
        );
        assert_eq!(
            Fixture::system_bodies(&state_dir),
            ["a thread de @ghost não iniciou: @ghost is no longer an agent of the workspace"]
        );
        assert_eq!(Fixture::queue(&state_dir), (vec!["t3".into()], vec![]));
        fixture.assert_queue_invariants(&state_dir, 1);
    }

    // A change of the limit applies at the next admission point: a higher
    // limit starts queued threads at the folder check, and a lower one
    // stops nothing.
    #[tokio::test]
    async fn a_new_limit_applies_to_the_next_threads() {
        let mut fixture = Fixture::new("queue-limit");
        let (_, state_dir, workspace_id) = queue_workspace(&mut fixture, 1);
        // A third agent: a mention of chief in #geral would wait for t1 (#17).
        Fixture::agent(&state_dir, "coder");
        fixture.mention(&workspace_id, "geral", "@chief um");
        fixture.mention(&workspace_id, "geral", "@reviewer dois");

        Fixture::set_limit(&state_dir, 2);
        fixture.app.refresh_folder_connections();

        assert_eq!(
            Fixture::queue(&state_dir),
            (vec!["t1".into(), "t2".into()], vec![])
        );

        Fixture::set_limit(&state_dir, 1);
        fixture.app.refresh_folder_connections();
        fixture.mention(&workspace_id, "geral", "@coder três");
        assert_eq!(
            Fixture::queue(&state_dir),
            (vec!["t1".into(), "t2".into()], vec!["t3".into()]),
            "a lower limit stops nothing"
        );
        fixture.finish_turn(fixture.running_pane("t1"));
        assert_eq!(
            Fixture::queue(&state_dir).1,
            ["t3"],
            "two still hold a slot"
        );
        fixture.finish_turn(fixture.running_pane("t2"));
        assert_eq!(Fixture::queue(&state_dir), (vec!["t3".into()], vec![]));
        fixture.assert_queue_invariants(&state_dir, 1);
    }

    // `max_active_threads = 0` is invalid: the folder check reads no limit,
    // so the queue waits and starts nothing.
    #[tokio::test]
    async fn a_limit_of_zero_starts_nothing() {
        let mut fixture = Fixture::new("queue-zero");
        let (_, state_dir, workspace_id) = queue_workspace(&mut fixture, 1);
        fixture.mention(&workspace_id, "geral", "@chief um");
        fixture.mention(&workspace_id, "geral", "@reviewer dois");
        Fixture::set_limit(&state_dir, 0);

        fixture.finish_turn(fixture.running_pane("t1"));

        assert_eq!(Fixture::queue(&state_dir), (vec![], vec!["t2".into()]));
        let root = state_dir.parent().unwrap();
        let err = crate::regents::folder::read_manifest(root).unwrap_err();
        assert!(
            err.to_string()
                .contains("max_active_threads is 0, the minimum is 1"),
            "{err}"
        );
    }

    // A closed workspace fails its queued threads.
    #[tokio::test]
    async fn closing_the_workspace_fails_its_queued_threads() {
        let mut fixture = Fixture::new("queue-close-ws");
        let (_, state_dir, workspace_id) = queue_workspace(&mut fixture, 1);
        fixture.mention(&workspace_id, "geral", "@chief um");
        fixture.mention(&workspace_id, "geral", "@reviewer dois");

        let closed = fixture.request("workspace.close", json!({"workspace_id": workspace_id}));

        assert!(closed.get("error").is_none(), "{closed}");
        let records = Fixture::records(&state_dir);
        assert_eq!(records[0].end_reason.as_deref(), Some(PANE_CLOSED));
        assert_eq!(records[1].state, ThreadState::Failed);
        assert_eq!(records[1].end_reason.as_deref(), Some(WORKSPACE_CLOSED));
        assert!(Fixture::system_bodies(&state_dir)
            .contains(&format!("a thread de @reviewer falhou: {WORKSPACE_CLOSED}")));
        assert!(fixture.app.running_threads.is_empty());
    }

    // A disconnected folder keeps its queue: it drains when it reconnects.
    #[tokio::test]
    async fn a_disconnected_folder_keeps_its_queue() {
        let mut fixture = Fixture::new("queue-disconnected");
        let (_, state_dir, workspace_id) = queue_workspace(&mut fixture, 1);
        fixture.mention(&workspace_id, "geral", "@chief um");
        fixture.mention(&workspace_id, "geral", "@reviewer dois");
        let manifest = state_dir.join("workspace.toml");
        let text = std::fs::read_to_string(&manifest).unwrap();
        std::fs::rename(&manifest, state_dir.join("moved.toml")).unwrap();
        fixture.app.refresh_folder_connections();

        fixture.exit(fixture.running_pane("t1"));

        assert_eq!(Fixture::queue(&state_dir), (vec![], vec!["t2".into()]));
        std::fs::write(&manifest, text).unwrap();
        fixture.app.refresh_folder_connections();
        assert_eq!(Fixture::queue(&state_dir), (vec!["t2".into()], vec![]));
    }

    // Restart and handoff: the queue stays in the registry, and the new
    // server drains it after it marks the threads of the old one
    // interrupted, once.
    #[tokio::test]
    async fn a_new_server_drains_the_queue_after_a_restart_or_a_handoff() {
        for handoff in [false, true] {
            let mut old = Fixture::new(&format!("queue-restart-old-{handoff}"));
            let (_, state_dir, workspace_id) = queue_workspace(&mut old, 1);
            // A third agent: a mention of chief in #geral would wait for t1
            // (#17).
            Fixture::agent(&state_dir, "coder");
            old.mention(&workspace_id, "geral", "@chief um");
            old.mention(&workspace_id, "geral", "@reviewer dois");
            old.mention(&workspace_id, "geral", "@coder três");
            if handoff {
                old.app.interrupt_running_threads();
                assert_eq!(
                    Fixture::queue(&state_dir).1,
                    ["t2", "t3"],
                    "the old server drains nothing"
                );
            }
            shutdown_test_runtimes(&mut old.app);
            let folder = state_dir.parent().unwrap().to_path_buf();

            let mut new = Fixture::new(&format!("queue-restart-new-{handoff}"));
            let added = new.request(
                "workspace.add",
                json!({"path": folder.display().to_string(), "focus": true}),
            );

            assert_eq!(added["result"]["type"], "workspace_added", "{added}");
            let records = Fixture::records(&state_dir);
            assert_eq!(records[0].state, ThreadState::Interrupted);
            let reason = if handoff {
                SERVER_HANDOFF
            } else {
                SERVER_RESTARTED
            };
            assert_eq!(
                Fixture::system_bodies(&state_dir),
                [format!("a thread de @chief foi interrompida: {reason}")],
                "one interruption message"
            );
            assert_eq!(
                Fixture::queue(&state_dir),
                (vec!["t2".into()], vec!["t3".into()])
            );
            new.assert_queue_invariants(&state_dir, 1);
        }
    }

    // Identity: with adversarial pane, tab and workspace IDs before it, the
    // queue starts its threads in the hidden panes of its own workspace.
    #[tokio::test]
    async fn the_queue_keeps_the_identity_invariants_of_an_adversarial_state() {
        let mut fixture = Fixture::new("queue-adversarial");
        fixture.app.state = crate::app::AppState::test_with_adversarial_identity_state();
        fixture.app.state.assert_invariants_for_test();
        let (ws_idx, state_dir, workspace_id) = queue_workspace(&mut fixture, 1);
        assert_ne!(ws_idx, 0);
        fixture.mention(&workspace_id, "geral", "@chief um @reviewer dois");
        fixture.assert_queue_invariants(&state_dir, 1);

        fixture.finish_turn(fixture.running_pane("t1"));

        fixture.assert_queue_invariants(&state_dir, 1);
        let pane_id = fixture.running_pane("t2");
        assert_eq!(
            fixture.app.find_pane(pane_id).map(|(index, _)| index),
            Some(ws_idx)
        );
        assert!(fixture.app.state.workspaces[ws_idx]
            .background_panes
            .contains_key(&pane_id));
        fixture.finish_turn(pane_id);
        fixture.assert_queue_invariants(&state_dir, 1);
        assert!(fixture.app.state.workspaces[ws_idx]
            .background_panes
            .is_empty());
    }

    /// The reference model of the queue: FIFO, a slot counter, the
    /// absorption rule and the pending mention (#17): a mention of the pair
    /// of an active thread without one waits in the newest such thread, its
    /// first idle after work gets it, and the next idle or an end gives it
    /// to the queue.
    #[derive(Default)]
    struct QueueModel {
        next_id: u32,
        limit: usize,
        /// Active thread numbers, oldest first.
        active: Vec<u32>,
        queue: std::collections::VecDeque<(u32, &'static str, &'static str)>,
        /// Agent and channel of each active thread.
        pairs: std::collections::BTreeMap<u32, (&'static str, &'static str)>,
        /// The open pending mention of an active thread: true once delivered.
        pending: std::collections::BTreeMap<u32, bool>,
    }

    impl QueueModel {
        fn mention(&mut self, agent: &'static str, channel: &'static str) {
            let waits_in = self
                .active
                .iter()
                .copied()
                .filter(|id| self.pairs[id] == (agent, channel) && !self.pending.contains_key(id))
                .max();
            match waits_in {
                Some(id) if !self.has_queued(agent, channel) => {
                    self.pending.insert(id, false);
                }
                _ => self.admit(agent, channel),
            }
            self.drain();
        }

        fn has_queued(&self, agent: &str, channel: &str) -> bool {
            self.queue
                .iter()
                .any(|(_, a, c)| *a == agent && *c == channel)
        }

        fn admit(&mut self, agent: &'static str, channel: &'static str) {
            if !self.has_queued(agent, channel) {
                self.next_id += 1;
                self.queue.push_back((self.next_id, agent, channel));
            }
        }

        /// The thread at `index` works and goes idle.
        fn finish(&mut self, index: usize) {
            let id = self.active[index];
            match self.pending.get(&id) {
                Some(false) => {
                    self.pending.insert(id, true);
                }
                _ => self.end(index),
            }
        }

        fn end(&mut self, index: usize) {
            let id = self.active.remove(index);
            let (agent, channel) = self.pairs.remove(&id).unwrap();
            if self.pending.remove(&id).is_some() {
                self.admit(agent, channel);
            }
            self.drain();
        }

        fn drain(&mut self) {
            while self.active.len() < self.limit {
                let Some((id, agent, channel)) = self.queue.pop_front() else {
                    return;
                };
                self.active.push(id);
                self.pairs.insert(id, (agent, channel));
            }
        }

        fn ids(&self) -> (Vec<String>, Vec<String>) {
            let mut active = self.active.clone();
            active.sort();
            (
                active.iter().map(|id| format!("t{id}")).collect(),
                self.queue
                    .iter()
                    .map(|(id, _, _)| format!("t{id}"))
                    .collect(),
            )
        }
    }

    // The model and the server take the same deterministic events and must
    // agree after each one; the invariants hold after each one.
    #[tokio::test]
    async fn the_queue_follows_its_reference_model() {
        const AGENTS: [&str; 3] = ["chief", "reviewer", "coder"];
        const CHANNELS: [&str; 2] = ["geral", "dev"];
        let (mut waited, mut delivered) = (0, 0);
        for seed in [1_u64, 7, 42] {
            let mut fixture = Fixture::new(&format!("queue-model-{seed}"));
            let (_, state_dir, workspace_id) = queue_workspace(&mut fixture, 2);
            Fixture::agent(&state_dir, "coder");
            fixture.request(
                "channel.create",
                json!({"workspace_id": workspace_id, "channel": "dev"}),
            );
            let mut model = QueueModel {
                limit: 2,
                ..QueueModel::default()
            };
            let mut state = seed;
            let mut next = |bound: u64| {
                // A linear congruential generator: deterministic, no crate.
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (state >> 33) % bound
            };
            for step in 0..60 {
                let event = next(10);
                let running = model.active.len();
                match event {
                    0..=4 => {
                        let agent = AGENTS[next(3) as usize];
                        let channel = CHANNELS[next(2) as usize];
                        fixture.mention(&workspace_id, channel, &format!("@{agent} passo {step}"));
                        model.mention(agent, channel);
                    }
                    5..=7 if running > 0 => {
                        let index = next(running as u64) as usize;
                        let thread_id = format!("t{}", {
                            let mut active = model.active.clone();
                            active.sort();
                            active[index]
                        });
                        let pane_id = fixture.running_pane(&thread_id);
                        let position = model
                            .active
                            .iter()
                            .position(|id| format!("t{id}") == thread_id)
                            .unwrap();
                        match event {
                            5 => {
                                fixture.report(pane_id, &["working", "idle"]);
                                model.finish(position);
                            }
                            6 => {
                                fixture.exit(pane_id);
                                model.end(position);
                            }
                            _ => {
                                let public_pane_id = fixture.public_pane_id(pane_id);
                                fixture.request("pane.close", json!({"pane_id": public_pane_id}));
                                model.end(position);
                            }
                        }
                    }
                    8 | 9 => {
                        let limit = 1 + next(3) as usize;
                        Fixture::set_limit(&state_dir, limit as u32);
                        fixture.app.refresh_folder_connections();
                        model.limit = limit;
                        model.drain();
                    }
                    _ => {}
                }
                assert_eq!(
                    Fixture::queue(&state_dir),
                    model.ids(),
                    "seed {seed}, step {step}"
                );
                fixture.assert_queue_invariants(&state_dir, model.limit);
                waited += model
                    .pending
                    .values()
                    .filter(|delivered| !**delivered)
                    .count();
                delivered += model
                    .pending
                    .values()
                    .filter(|delivered| **delivered)
                    .count();
            }
        }
        assert!(
            waited > 0 && delivered > 0,
            "the events reach both open phases: {waited} {delivered}"
        );
    }

    #[test]
    fn the_prompt_carries_the_mention_and_the_twenty_messages_before_it() {
        let folder = TempFolder::new("app-threads-prompt");
        std::fs::create_dir_all(folder.0.join("channels").join("geral")).unwrap();
        let channel = crate::regents::channel::open(&folder.0, "geral").unwrap();
        let post = |body: String| {
            channel
                .post(
                    NewMessage {
                        author: Author {
                            kind: AuthorKind::Human,
                            id: "rafael".into(),
                        },
                        body,
                        reply_to: None,
                        origin_thread_id: None,
                        mentions: Vec::new(),
                    },
                    time::OffsetDateTime::now_utc(),
                )
                .unwrap()
        };
        for number in 1..=21 {
            post(format!("msg-{number:02}"));
        }
        let mention = post("@chief olá".into());
        post("depois da menção".into());

        let prompt = mention_prompt(&channel, &mention, None);

        assert_eq!(adapter::RECENT_MESSAGES, 20);
        // The mention is the newest of the 20 messages, so 19 come before it.
        for kept in 3..=21 {
            assert!(prompt.contains(&format!("msg-{kept:02}")), "{prompt}");
        }
        assert!(
            !prompt.contains("msg-02"),
            "the 21st message is in: {prompt}"
        );
        assert!(!prompt.contains("msg-01"), "{prompt}");
        assert!(!prompt.contains("depois da menção"), "{prompt}");
        assert!(prompt.contains("@chief olá"));
    }

    // The pending mention (#17). Two agents, chief and reviewer, limit 3:
    // `@chief um` opens t1, and a second mention of chief in #geral waits
    // for the decision of t1.

    impl Fixture {
        /// A workspace with t1, a running thread of chief opened by
        /// `@chief um`, and the mention `@chief dois` pending in it.
        fn pending_workspace(&mut self) -> (PathBuf, String, PaneId, u64) {
            let (_, state_dir, workspace_id) = queue_workspace(self, 3);
            self.mention(&workspace_id, "geral", "@chief um");
            let second = self.mention(&workspace_id, "geral", "@chief dois");
            (state_dir, workspace_id, self.running_pane("t1"), second)
        }

        /// `thread.accept` or `thread.fork` with the credential of the
        /// thread `thread_id` in `pane_id`.
        fn decide(
            &mut self,
            workspace_id: &str,
            method: &str,
            pane_id: PaneId,
            thread_id: &str,
        ) -> Value {
            let token = self.app.running_threads[&pane_id].token.clone();
            self.request(
                method,
                json!({"workspace_id": workspace_id, "thread_id": thread_id, "thread_token": token}),
            )
        }

        fn pending(state_dir: &Path) -> threads::PendingMention {
            threads::registry(state_dir)
                .latest_pending_mention("t1")
                .unwrap()
                .unwrap()
        }

        /// Writes `mention_decision_timeout_seconds = seconds`.
        fn set_decision_timeout(state_dir: &Path, seconds: u64) {
            let path = state_dir.join("workspace.toml");
            let text = std::fs::read_to_string(&path).unwrap();
            let line = text
                .lines()
                .find(|line| line.starts_with("mention_decision_timeout_seconds"))
                .unwrap()
                .to_owned();
            std::fs::write(
                &path,
                text.replace(
                    &line,
                    &format!("mention_decision_timeout_seconds = {seconds}"),
                ),
            )
            .unwrap();
        }
    }

    // AC1: with accept, no new thread opens and the mention belongs to the
    // active thread: its next turn starts at the mention.
    #[tokio::test]
    async fn with_accept_no_thread_opens_and_the_mention_belongs_to_the_active_thread() {
        let mut fixture = Fixture::new("pending-accept");
        let (state_dir, workspace_id, pane_id, second) = fixture.pending_workspace();
        assert_eq!(Fixture::records(&state_dir).len(), 1);
        assert_eq!(
            Fixture::pending(&state_dir).phase,
            crate::regents::pending::Phase::Waiting
        );
        let early = fixture.decide(&workspace_id, "thread.accept", pane_id, "t1");
        assert_eq!(early["error"]["code"], "mention_not_delivered", "{early}");

        fixture.report(pane_id, &["working", "idle"]);

        assert!(
            fixture.app.running_threads.contains_key(&pane_id),
            "the done waits"
        );
        // The PTY echoes what the server typed: the decision prompt with
        // the mention.
        let terminal_id = fixture.app.running_threads[&pane_id].terminal_id.clone();
        let mut screen = String::new();
        for _ in 0..50 {
            screen = fixture
                .app
                .terminal_runtimes
                .get(&terminal_id)
                .unwrap()
                .recent_unwrapped_text_snapshot(OUTPUT_LINES)
                .text;
            if screen.contains("regents thread fork") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(screen.contains(&format!("Mensagem [{second}]")), "{screen}");
        assert!(screen.contains("@chief dois"), "{screen}");
        assert!(screen.contains("regents thread accept"), "{screen}");
        assert_eq!(
            Fixture::pending(&state_dir).phase,
            crate::regents::pending::Phase::Delivered
        );
        assert_eq!(
            Fixture::records(&state_dir)[0].turn,
            1,
            "the decision is the next turn"
        );
        let accepted = fixture.decide(&workspace_id, "thread.accept", pane_id, "t1");
        assert_eq!(
            accepted["result"]["type"], "thread_mention_decided",
            "{accepted}"
        );
        assert_eq!(accepted["result"]["decision"], "accepted", "{accepted}");
        assert_eq!(accepted["result"]["message_id"], second, "{accepted}");
        let again = fixture.decide(&workspace_id, "thread.accept", pane_id, "t1");
        assert_eq!(
            again["result"]["decision"], "accepted",
            "idempotent: {again}"
        );
        let fork = fixture.decide(&workspace_id, "thread.fork", pane_id, "t1");
        assert_eq!(fork["error"]["code"], "mention_already_decided", "{fork}");
        let records = Fixture::records(&state_dir);
        assert_eq!(records.len(), 1, "no new thread");
        assert_eq!(
            (records[0].turn, records[0].turn_message_id),
            (1, Some(second))
        );
        assert_eq!(
            fixture.app.running_threads[&pane_id].turn_message_id,
            Some(second)
        );

        fixture.finish_turn(pane_id);
        assert_eq!(Fixture::records(&state_dir)[0].state, ThreadState::Done);
        fixture.assert_queue_invariants(&state_dir, 3);
    }

    // AC2: with fork, a new thread opens for the mention, and the decision
    // turn of the active thread posts no reply.
    #[tokio::test]
    async fn with_fork_a_new_thread_opens_for_the_mention() {
        let mut fixture = Fixture::new("pending-fork");
        let (state_dir, workspace_id, pane_id, second) = fixture.pending_workspace();
        // The agent gets the mention and runs `regents thread fork`.
        fixture.report(pane_id, &["working", "idle", "working"]);

        let forked = fixture.decide(&workspace_id, "thread.fork", pane_id, "t1");

        assert_eq!(forked["result"]["decision"], "forked", "{forked}");
        assert_eq!(forked["result"]["fork_thread_id"], "t2", "{forked}");
        let records = Fixture::records(&state_dir);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].origin_message_id, Some(second));
        assert_eq!(
            (records[1].depth, records[1].opener_thread_id.clone()),
            (1, None)
        );
        let prompt = fixture.running_argv("t2").pop().unwrap();
        assert!(prompt.contains("@chief dois"), "{prompt}");
        fixture.finish_turn(pane_id);
        assert!(
            !Fixture::messages(&state_dir)
                .iter()
                .any(|message| message.origin_thread_id.as_deref() == Some("t1")),
            "no capture of the decision turn"
        );
        fixture.assert_queue_invariants(&state_dir, 3);
    }

    // AC3: without an answer until the timeout, a new thread opens.
    #[tokio::test]
    async fn without_an_answer_until_the_timeout_a_new_thread_opens() {
        let mut fixture = Fixture::new("pending-timeout");
        let (_, state_dir, workspace_id) = queue_workspace(&mut fixture, 3);
        Fixture::set_decision_timeout(&state_dir, 0);
        fixture.mention(&workspace_id, "geral", "@chief um");
        let pane_id = fixture.running_pane("t1");
        let second = fixture.mention(&workspace_id, "geral", "@chief dois");
        assert_eq!(Fixture::records(&state_dir).len(), 1, "it waits");

        fixture.app.check_folder_thread_queues();

        let pending = Fixture::pending(&state_dir);
        assert_eq!(pending.phase, crate::regents::pending::Phase::TimedOut);
        assert_eq!(pending.fork_thread_id.as_deref(), Some("t2"));
        assert_eq!(
            Fixture::records(&state_dir)[1].origin_message_id,
            Some(second)
        );
        assert!(
            fixture.app.running_threads.contains_key(&pane_id),
            "t1 goes on"
        );
        assert_eq!(
            Fixture::system_bodies(&state_dir),
            [format!(
                "@chief não decidiu sobre a mensagem {second} a tempo; uma thread nova a recebe"
            )]
        );
        let late = fixture.decide(&workspace_id, "thread.accept", pane_id, "t1");
        assert_eq!(late["error"]["code"], "mention_already_decided", "{late}");
        fixture.assert_queue_invariants(&state_dir, 3);
    }

    // The deadline also ends a decision turn whose idle already went by.
    #[tokio::test]
    async fn a_timeout_after_the_delivery_ends_an_idle_decision_turn() {
        let mut fixture = Fixture::new("pending-timeout-idle");
        let (state_dir, _, pane_id, _) = fixture.pending_workspace();
        fixture.report(pane_id, &["working", "idle"]);
        // An idle without new work: the decision turn did not end yet.
        fixture.report(pane_id, &["idle"]);
        assert!(fixture.app.running_threads.contains_key(&pane_id));
        Fixture::sql(&state_dir, "UPDATE pending_mentions SET decide_by = 0");

        fixture.app.check_folder_thread_queues();

        assert_eq!(
            Fixture::pending(&state_dir).phase,
            crate::regents::pending::Phase::TimedOut
        );
        assert!(!fixture.app.running_threads.contains_key(&pane_id));
        let records = Fixture::records(&state_dir);
        assert_eq!(records[0].state, ThreadState::Done);
        assert_eq!(records[1].state, ThreadState::Active);
        fixture.assert_queue_invariants(&state_dir, 3);
    }

    // AC4: a mention of the same agent in another channel opens a new
    // thread at once.
    #[tokio::test]
    async fn a_mention_in_another_channel_opens_a_new_thread_at_once() {
        let mut fixture = Fixture::new("pending-other-channel");
        let (_, state_dir, workspace_id) = queue_workspace(&mut fixture, 3);
        fixture.request(
            "channel.create",
            json!({"workspace_id": workspace_id, "channel": "dev"}),
        );
        fixture.mention(&workspace_id, "geral", "@chief um");

        fixture.mention(&workspace_id, "dev", "@chief em dev");

        assert_eq!(
            Fixture::queue(&state_dir),
            (vec!["t1".into(), "t2".into()], vec![])
        );
        assert!(threads::registry(&state_dir)
            .open_pending_mentions()
            .unwrap()
            .is_empty());
        assert_eq!(
            Fixture::records(&state_dir)[1].channel.as_deref(),
            Some("dev")
        );
    }

    // Table: an idle after the delivery without a decision is a fork, and
    // the thread is done.
    #[tokio::test]
    async fn an_idle_after_the_delivery_without_a_decision_forks() {
        let mut fixture = Fixture::new("pending-idle-fork");
        let (state_dir, _, pane_id, _) = fixture.pending_workspace();
        fixture.report(pane_id, &["working", "idle"]);

        fixture.finish_turn(pane_id);

        assert_eq!(
            Fixture::pending(&state_dir).phase,
            crate::regents::pending::Phase::Forked
        );
        assert_eq!(Fixture::queue(&state_dir), (vec!["t2".into()], vec![]));
    }

    // Table: the delivery waits for the end of the approval; text typed in
    // an approval prompt answers it (#17 evidence).
    #[tokio::test]
    async fn a_blocked_thread_gets_the_mention_after_the_approval() {
        let mut fixture = Fixture::new("pending-blocked");
        let (state_dir, _, pane_id, _) = fixture.pending_workspace();

        fixture.report(pane_id, &["working", "blocked"]);
        assert_eq!(
            Fixture::pending(&state_dir).phase,
            crate::regents::pending::Phase::Waiting
        );

        fixture.report(pane_id, &["idle"]);
        assert_eq!(
            Fixture::pending(&state_dir).phase,
            crate::regents::pending::Phase::Delivered
        );
        assert!(fixture.app.running_threads.contains_key(&pane_id));
    }

    // Table: a thread decides only about its own mention, with its own
    // credential.
    #[tokio::test]
    async fn a_thread_cannot_decide_the_mention_of_another_thread() {
        let mut fixture = Fixture::new("pending-auth");
        let (state_dir, workspace_id, pane_id, _) = fixture.pending_workspace();
        fixture.mention(&workspace_id, "geral", "@reviewer oi");
        let reviewer = fixture.running_pane("t2");
        fixture.report(pane_id, &["working", "idle"]);

        let own = fixture.decide(&workspace_id, "thread.accept", reviewer, "t2");
        assert_eq!(own["error"]["code"], "no_pending_mention", "{own}");
        let borrowed = fixture.decide(&workspace_id, "thread.accept", reviewer, "t1");
        assert_eq!(
            borrowed["error"]["code"], "invalid_thread_credential",
            "{borrowed}"
        );
        let anonymous = fixture.request("thread.fork", json!({"workspace_id": workspace_id}));
        assert_eq!(
            anonymous["error"]["code"], "invalid_thread_credential",
            "{anonymous}"
        );
        assert_eq!(
            Fixture::pending(&state_dir).phase,
            crate::regents::pending::Phase::Delivered
        );
        assert_eq!(Fixture::records(&state_dir).len(), 2);
    }

    // Table: restart. A pending mention whose thread no process runs goes
    // to a new thread at the next folder check; an exit forks at once.
    #[tokio::test]
    async fn a_restart_or_an_exit_gives_the_pending_mention_to_a_new_thread() {
        let mut fixture = Fixture::new("pending-restart");
        let (state_dir, _, _, second) = fixture.pending_workspace();

        fixture.app.interrupt_running_threads();
        fixture.app.check_folder_thread_queues();

        let records = Fixture::records(&state_dir);
        assert_eq!(records[0].state, ThreadState::Interrupted);
        assert_eq!(records[1].origin_message_id, Some(second));
        assert_eq!(
            Fixture::pending(&state_dir).phase,
            crate::regents::pending::Phase::Forked
        );

        let mut fixture = Fixture::new("pending-exit");
        let (state_dir, _, pane_id, _) = fixture.pending_workspace();
        fixture.exit(pane_id);
        assert_eq!(
            Fixture::pending(&state_dir).phase,
            crate::regents::pending::Phase::Forked
        );
        assert_eq!(Fixture::queue(&state_dir), (vec!["t2".into()], vec![]));
    }
}
