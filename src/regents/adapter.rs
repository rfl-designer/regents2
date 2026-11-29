//! CLI adapters (Regents): they turn an agent definition and the prompt of a
//! thread turn into the command line of the agent CLI (a new session or a
//! resumed one), and read the last reply of a thread turn from the CLI
//! session. Only `last_reply` and `has_session` read files. claude takes a
//! session ID from Regents; codex and agy pick their own, and the herdr
//! integration of the CLI reports it from the thread pane (#22).

use std::path::{Path, PathBuf};

use super::agents::{AgentCli, AgentDefinition, Approval};
use super::channel::{AuthorKind, Message};

/// How many recent channel messages the initial prompt carries.
pub(crate) const RECENT_MESSAGES: u32 = 20;
/// The last line of each initial prompt: the reply on a screen starts after
/// its echo.
pub(crate) const PROMPT_LAST_LINE: &str = "A wiki do workspace começa em .regents/wiki/index.md.";

/// The reply of the last turn of a CLI session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnReply {
    /// Index of the turn in the session, from 0.
    pub(crate) turn: u32,
    /// The last text of the agent in the turn; `None` when the turn has no
    /// text, for example only tool calls.
    pub(crate) text: Option<String>,
}

/// Where each agent CLI keeps its sessions: `~/.claude`, `~/.codex` and
/// `~/.gemini/antigravity-cli`.
#[derive(Debug, Default)]
pub(crate) struct CliHomes {
    pub(crate) claude: Option<PathBuf>,
    pub(crate) codex: Option<PathBuf>,
    pub(crate) agy: Option<PathBuf>,
}

impl CliHomes {
    pub(crate) fn from_env() -> Self {
        Self {
            claude: crate::integration::claude_dir().ok(),
            codex: crate::integration::codex_dir().ok(),
            agy: crate::integration::home_dir()
                .ok()
                .map(|home| home.join(".gemini").join("antigravity-cli")),
        }
    }

    pub(crate) fn get(&self, cli: AgentCli) -> Option<&Path> {
        match cli {
            AgentCli::Claude => self.claude.as_deref(),
            AgentCli::Codex => self.codex.as_deref(),
            AgentCli::Agy => self.agy.as_deref(),
        }
    }
}

/// The reply of the last turn of the CLI session `session_id`, from its
/// transcript under `cli_home`. `None` when the session has no transcript
/// or no turn, and always for codex and agy: their screen reply is the
/// reply.
/// shortcut: codex rollouts and agy conversation databases are not read;
/// parse them when the screen reply is not enough.
pub(crate) fn last_reply(cli: AgentCli, session_id: &str, cli_home: &Path) -> Option<TurnReply> {
    match cli {
        AgentCli::Claude => claude_last_reply(
            &std::fs::read_to_string(claude_transcript(cli_home, session_id)?).ok()?,
        ),
        AgentCli::Codex | AgentCli::Agy => None,
    }
}

/// True when the CLI session `session_id` has a transcript under
/// `cli_home`, so the CLI can resume it.
pub(crate) fn has_session(cli: AgentCli, session_id: &str, cli_home: &Path) -> bool {
    is_plain_session_id(session_id)
        && match cli {
            AgentCli::Claude => claude_transcript(cli_home, session_id).is_some(),
            AgentCli::Codex => codex_rollout(cli_home, session_id),
            AgentCli::Agy => cli_home
                .join("conversations")
                .join(format!("{session_id}.db"))
                .is_file(),
        }
}

/// True when `session_id` is `[A-Za-z0-9_-]+` and does not start with `-`.
/// A pane report names codex and agy sessions: the ID becomes a file name
/// and a CLI argument, so it cannot hold a path or read as a flag.
pub(crate) fn is_plain_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && !session_id.starts_with('-')
        && session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// codex keeps a session in `sessions/<year>/<month>/<day>/rollout-<time>-<session>.jsonl`,
/// and compresses older ones to `.jsonl.zst`.
fn codex_rollout(cli_home: &Path, session_id: &str) -> bool {
    let suffix = format!("-{session_id}.jsonl");
    let mut folders = vec![cli_home.join("sessions")];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for path in entries.filter_map(Result::ok).map(|entry| entry.path()) {
            if path.is_dir() {
                folders.push(path);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                // After `rollout-`, the time has 19 bytes: `2026-11-28T14-26-27`.
                .and_then(|name| name.strip_prefix("rollout-")?.get(19..))
                .is_some_and(|rest| rest.strip_suffix(".zst").unwrap_or(rest) == suffix)
            {
                return true;
            }
        }
    }
    false
}

/// claude keeps a session in `projects/<folder>/<session>.jsonl`; the
/// session ID is unique, so the folder name needs no rule.
fn claude_transcript(cli_home: &Path, session_id: &str) -> Option<std::path::PathBuf> {
    let file = format!("{session_id}.jsonl");
    std::fs::read_dir(cli_home.join("projects"))
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path().join(&file))
        .find(|path| path.is_file())
}

/// The last turn of a claude transcript (JSONL, checked with claude
/// 2.1.332). A turn starts at a `user` record with a prompt, not only tool
/// results. Its reply is the last `text` block of the `assistant` records
/// after it: thinking, tool calls, sidechain (subagent) and metadata records
/// are not part of it.
fn claude_last_reply(transcript: &str) -> Option<TurnReply> {
    let mut prompts = 0u32;
    let mut text = None;
    for line in transcript.lines() {
        let Ok(record) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if record["isSidechain"] == true {
            continue;
        }
        let content = &record["message"]["content"];
        match record["type"].as_str() {
            Some("user") if record["isMeta"] != true && is_prompt(content) => {
                prompts += 1;
                text = None;
            }
            Some("assistant") => {
                let blocks = content.as_array().into_iter().flatten();
                for block in blocks.filter(|block| block["type"] == "text") {
                    if let Some(value) = block["text"].as_str() {
                        text = Some(value.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    Some(TurnReply {
        turn: prompts.checked_sub(1)?,
        text: text.filter(|text| !text.trim().is_empty()),
    })
}

fn is_prompt(content: &serde_json::Value) -> bool {
    content.is_string()
        || content
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|block| block["type"] != "tool_result"))
}

/// The reply on the screen of a thread whose session has no transcript:
/// the text after the echo of the initial prompt. `None` without the echo,
/// because then the screen shows no turn, only the CLI.
pub(crate) fn screen_reply(screen: &str) -> Option<String> {
    let start = screen.rfind(PROMPT_LAST_LINE)? + PROMPT_LAST_LINE.len();
    let reply = screen[start..].trim();
    (!reply.is_empty()).then(|| reply.to_owned())
}

/// The command line of a new thread of `agent`. For claude, `session_id`
/// names the CLI session, so the thread can resume it later
/// (`claude --resume <id>`); codex and agy pick their own ID. An empty
/// `prompt` starts the CLI without one, for a direct conversation (#26).
pub(crate) fn launch_argv(agent: &AgentDefinition, prompt: &str, session_id: &str) -> Vec<String> {
    match agent.cli {
        AgentCli::Claude => claude_argv(agent, prompt, "--session-id", session_id),
        AgentCli::Codex => codex_argv(agent, prompt, None),
        AgentCli::Agy => agy_argv(agent, prompt, None),
    }
}

/// The command line that resumes the CLI session `session_id` of a done
/// thread of `agent` with `prompt`.
pub(crate) fn resume_argv(agent: &AgentDefinition, prompt: &str, session_id: &str) -> Vec<String> {
    match agent.cli {
        AgentCli::Claude => claude_argv(agent, prompt, "--resume", session_id),
        AgentCli::Codex => codex_argv(agent, prompt, Some(session_id)),
        AgentCli::Agy => agy_argv(agent, prompt, Some(session_id)),
    }
}

/// codex takes the role as `developer_instructions` (a `-c` override of
/// its config, parsed as TOML), the model through `-m` and the prompt as
/// the positional argument; `codex resume <id> <prompt>` resumes. Like
/// claude, a resume passes the role and the model again. `approval = auto`
/// adds `--dangerously-bypass-approvals-and-sandbox`: `-a never` alone
/// keeps the sandbox, which blocks `regents channel post` (codex 0.172.0).
fn codex_argv(agent: &AgentDefinition, prompt: &str, resume: Option<&str>) -> Vec<String> {
    let mut argv = vec!["codex".to_owned()];
    if resume.is_some() {
        argv.push("resume".to_owned());
    }
    argv.extend(auto_approval_flag(
        agent,
        "--dangerously-bypass-approvals-and-sandbox",
    ));
    if !agent.role.is_empty() {
        argv.push("-c".to_owned());
        argv.push(format!(
            "developer_instructions={}",
            toml::Value::String(agent.role.clone())
        ));
    }
    if let Some(model) = &agent.model {
        argv.push("-m".to_owned());
        argv.push(model.clone());
    }
    argv.extend(resume.map(str::to_owned));
    argv.extend(prompt_arg(prompt));
    argv
}

/// agy has no flag for the role: it runs the custom agent of
/// `agy_role_file` (`--agent`). `--conversation <id>` resumes, and
/// `--prompt-interactive` starts an interactive session with the prompt.
/// `approval = auto` adds `--dangerously-skip-permissions` (agy 1.5.19).
fn agy_argv(agent: &AgentDefinition, prompt: &str, resume: Option<&str>) -> Vec<String> {
    let mut argv = vec!["agy".to_owned()];
    if let Some(session_id) = resume {
        argv.push("--conversation".to_owned());
        argv.push(session_id.to_owned());
    }
    argv.extend(auto_approval_flag(agent, "--dangerously-skip-permissions"));
    if !agent.role.is_empty() {
        argv.push("--agent".to_owned());
        argv.push(agy_agent_name(agent));
    }
    if let Some(model) = &agent.model {
        argv.push("--model".to_owned());
        argv.push(model.clone());
    }
    if !prompt.is_empty() {
        argv.push("--prompt-interactive".to_owned());
        argv.push(prompt.to_owned());
    }
    argv
}

fn agy_agent_name(agent: &AgentDefinition) -> String {
    format!("regents-{}", agent.name)
}

/// The custom agent that gives an agy thread its role: the file, relative to
/// the workspace folder, and its text (YAML front matter, then the role as
/// the system prompt). `None` for other CLIs and for an empty role.
/// Agent names are lowercase letters, digits, `-` and `_`, so the name needs
/// no YAML quoting.
pub(crate) fn agy_role_file(agent: &AgentDefinition) -> Option<(PathBuf, String)> {
    if agent.cli != AgentCli::Agy || agent.role.is_empty() {
        return None;
    }
    let name = agy_agent_name(agent);
    let text = format!(
        "---\n\
         name: {name}\n\
         description: Agente @{agent} do Regents. O Regents reescreve este arquivo a cada thread.\n\
         mainAgent: true\n\
         tools: [read_file, edit_file, write_file, run_command, manage_task, search_web]\n\
         ---\n\
         {role}\n",
        agent = agent.name,
        role = agent.role,
    );
    Some((
        Path::new(".agents")
            .join("agents")
            .join(format!("{name}.md")),
        text,
    ))
}

/// claude takes the role through `--append-system-prompt`, which keeps its
/// own system prompt, and the prompt as the positional argument of an
/// interactive session. The role and the model hold only for one run
/// (claude 2.1.332), so a resume passes them again. `approval = auto` adds
/// `--dangerously-skip-permissions`.
fn claude_argv(
    agent: &AgentDefinition,
    prompt: &str,
    session_flag: &str,
    session_id: &str,
) -> Vec<String> {
    let mut argv = vec![
        "claude".to_owned(),
        session_flag.to_owned(),
        session_id.to_owned(),
    ];
    argv.extend(auto_approval_flag(agent, "--dangerously-skip-permissions"));
    if !agent.role.is_empty() {
        argv.push("--append-system-prompt".to_owned());
        argv.push(agent.role.clone());
    }
    if let Some(model) = &agent.model {
        argv.push("--model".to_owned());
        argv.push(model.clone());
    }
    argv.extend(prompt_arg(prompt));
    argv
}

/// The positional prompt argument; none for an empty prompt.
fn prompt_arg(prompt: &str) -> Option<String> {
    (!prompt.is_empty()).then(|| prompt.to_owned())
}

/// `flag`, the no-approval mode of the CLI, when the agent has
/// `approval = auto`; `default` adds nothing, so the CLI can still block.
fn auto_approval_flag(agent: &AgentDefinition, flag: &str) -> Option<String> {
    (agent.approval == Approval::Auto).then(|| flag.to_owned())
}

/// The session ID of a new thread of `cli`: a new random version 4 UUID,
/// the form that `claude --session-id` takes. `None` for codex and agy,
/// which pick their own: the herdr integration reports it later.
pub(crate) fn new_session_id(cli: AgentCli) -> Option<String> {
    (cli == AgentCli::Claude).then(random_session_id)
}

fn random_session_id() -> String {
    let mut bytes = super::random_bytes(b"session");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// The first prompt of a thread opened by `mention`: the mention, the most
/// recent messages of the channel (oldest first) and how to read more and
/// answer. The wiki is never copied into the prompt, only pointed at.
/// `worktree_wiki` is the absolute `index.md` of the workspace for a thread
/// that runs in a git worktree, where `.regents/` is missing or old (#24).
pub(crate) fn initial_prompt(
    mention: &Message,
    recent: &[Message],
    worktree_wiki: Option<&Path>,
) -> String {
    let channel = &mention.channel;
    // No mention: the message came to the default agent of the channel.
    let (opening, label) = if mention.mentions.is_empty() {
        (
            "Você é o agente padrão do canal",
            "Mensagem sem menção que você recebeu",
        )
    } else {
        (
            "Você foi mencionado no canal",
            "Mensagem que mencionou você",
        )
    };
    let mut prompt = format!(
        "{opening} #{channel} do Regents.\n\n\
         {label} ({}):\n{}\n\n\
         Últimas mensagens do canal #{channel}, da mais antiga para a mais nova:\n",
        author_label(mention),
        mention.body,
    );
    for message in recent {
        prompt.push_str(&format!(
            "[{}] {}: {}\n",
            message.id,
            author_label(message),
            message.body
        ));
    }
    prompt.push_str(&format!(
        "\nPara ler mensagens mais antigas: regents channel read {channel} --before <id> --limit <n>\n\
         Para responder no canal: regents channel post {channel} \"<resposta>\"\n\
         {}{PROMPT_LAST_LINE}\n",
        worktree_wiki_line(worktree_wiki)
    ));
    prompt
}

/// The line before `PROMPT_LAST_LINE`, which stays fixed and short: it is
/// the anchor of the reply capture.
fn worktree_wiki_line(worktree_wiki: Option<&Path>) -> String {
    worktree_wiki.map_or_else(String::new, |index| {
        format!(
            "Você trabalha num git worktree: leia a wiki em {}, não na cópia do worktree.\n",
            index.display()
        )
    })
}

/// The prompt of a resumed thread: the threaded reply, or the system
/// message of a `thread resume` (#19), and the channel messages posted
/// since the previous turn started (`new`, oldest first). The session
/// already has the older context.
pub(crate) fn resume_prompt(
    reply: &Message,
    new: &[Message],
    worktree_wiki: Option<&Path>,
) -> String {
    let channel = &reply.channel;
    let opening = if reply.author.kind == AuthorKind::System {
        format!(
            "O Regents reiniciou e interrompeu o seu último turno no canal #{channel}. \
             Alguém retomou esta thread: continue o trabalho do turno interrompido.\n\n"
        )
    } else {
        format!(
            "Responderam a uma mensagem sua no canal #{channel} do Regents.\n\n\
             Resposta ({}):\n{}\n\n",
            author_label(reply),
            reply.body,
        )
    };
    let mut prompt = format!(
        "{opening}Mensagens novas do canal #{channel} desde o seu último turno, da mais antiga para a mais nova:\n"
    );
    for message in new {
        prompt.push_str(&format!(
            "[{}] {}: {}\n",
            message.id,
            author_label(message),
            message.body
        ));
    }
    prompt.push_str(&format!(
        "\nPara responder no canal: regents channel post {channel} \"<resposta>\"\n\
         {}{PROMPT_LAST_LINE}\n",
        worktree_wiki_line(worktree_wiki)
    ));
    prompt
}

/// True when an active thread of `cli` can get a new mention in its running
/// CLI session: the server types it into the pane at an idle (#17). Only
/// claude has a thread adapter; codex would use `codex queue` (#22).
pub(crate) fn has_mid_session_delivery(cli: AgentCli) -> bool {
    matches!(cli, AgentCli::Claude)
}

/// What the server types into an active thread at an idle when a new
/// mention of its agent waits in its channel: the whole mention, and how to
/// take it or leave it to a new thread.
pub(crate) fn decision_prompt(mention: &Message) -> String {
    let channel = &mention.channel;
    format!(
        "Uma nova mensagem mencionou você no canal #{channel} do Regents enquanto esta thread \
         está ativa.\n\n\
         Mensagem [{}] ({}):\n{}\n\n\
         Decida agora com um comando:\n\
         - regents thread accept: você trata a mensagem nesta thread e responde no canal com \
         regents channel post {channel} \"<resposta>\"\n\
         - regents thread fork: o Regents abre uma thread nova para a mensagem; depois disso, \
         não faça mais nada\n\
         {PROMPT_LAST_LINE}\n",
        mention.id,
        author_label(mention),
        // An ESC in the body could end the bracketed paste and type keys.
        mention.body.replace('\x1b', ""),
    )
}

fn author_label(message: &Message) -> String {
    let kind = match message.author.kind {
        AuthorKind::Human => "humano",
        AuthorKind::Agent => "agente",
        AuthorKind::System => "sistema",
        AuthorKind::Unknown => "desconhecido",
    };
    format!("{}, {kind}", message.author.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regents::agents::{Approval, Isolation};
    use crate::regents::channel::Author;

    fn agent(cli: AgentCli, model: Option<&str>) -> AgentDefinition {
        AgentDefinition {
            name: "chief".into(),
            cli,
            model: model.map(str::to_owned),
            isolation: Isolation::Shared,
            approval: Approval::Default,
            reserved: true,
            role: "Você é o Chief of Staff.".into(),
        }
    }

    fn message(id: u64, body: &str) -> Message {
        Message {
            id,
            channel: "geral".into(),
            author: Author {
                kind: AuthorKind::Human,
                id: "rafael".into(),
            },
            body: body.into(),
            reply_to: None,
            origin_thread_id: None,
            mentions: Vec::new(),
            created_at: "2026-11-27T18:04:05Z".into(),
            captured: false,
        }
    }

    /// A sanitized transcript of claude 2.1.332.
    fn transcript(name: &str) -> String {
        let path = format!(
            "{}/tests/fixtures/regents/claude-2.1.332/{name}.jsonl",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read_to_string(path).unwrap()
    }

    // #17: with accept, the thread has the whole mention, however long, and
    // the screen reply still starts after the echo of the prompt.
    #[test]
    fn the_decision_prompt_carries_the_whole_mention_and_both_commands() {
        let body = format!("@chief {}fim", "uma linha longa\n".repeat(400));

        let prompt = decision_prompt(&message(7, &body));

        assert!(prompt.contains(&body), "the whole body");
        assert!(prompt.contains("Mensagem [7] (rafael, humano)"), "{prompt}");
        assert!(prompt.contains("regents thread accept"));
        assert!(prompt.contains("regents thread fork"));
        assert!(prompt.contains("regents channel post geral"));
        assert!(prompt.trim_end().ends_with(PROMPT_LAST_LINE));
        let escaped = decision_prompt(&message(8, "@chief log\x1b[201~\r\x1b[31mfim"));
        assert!(!escaped.contains('\x1b'), "{escaped:?}");
        assert!(escaped.contains("@chief log[201~\r[31mfim"));
        assert!(has_mid_session_delivery(AgentCli::Claude));
        assert!(!has_mid_session_delivery(AgentCli::Codex));
        assert!(!has_mid_session_delivery(AgentCli::Agy));
    }

    #[test]
    fn the_reply_is_the_last_text_of_the_turn_after_its_tool_calls() {
        assert_eq!(
            claude_last_reply(&transcript("one-turn")),
            Some(TurnReply {
                turn: 0,
                text: Some("pronto, linha 1\nlinha 2".into()),
            })
        );
    }

    #[test]
    fn the_second_turn_has_its_own_index_and_reply() {
        assert_eq!(
            claude_last_reply(&transcript("two-turns")),
            Some(TurnReply {
                turn: 1,
                text: Some("segundo turno @reviewer".into()),
            })
        );
    }

    #[test]
    fn a_turn_with_only_tool_calls_has_no_reply() {
        assert_eq!(
            claude_last_reply(&transcript("tool-calls-only")),
            Some(TurnReply {
                turn: 0,
                text: None
            })
        );
    }

    #[test]
    fn a_sidechain_record_is_not_the_reply() {
        assert_eq!(
            claude_last_reply(&transcript("one-turn-then-sidechain"))
                .and_then(|reply| reply.text)
                .as_deref(),
            Some("pronto, linha 1\nlinha 2")
        );
    }

    #[test]
    fn a_transcript_without_a_prompt_has_no_turn() {
        assert_eq!(claude_last_reply(""), None);
        assert_eq!(claude_last_reply("not json\n{\"type\":\"mode\"}"), None);
    }

    #[test]
    fn last_reply_finds_the_session_in_any_project_folder() {
        let home = crate::regents::store::TempFolder::new("adapter-transcript");
        let project = home.0.join("projects").join("-tmp-projeto");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("sid.jsonl"), transcript("one-turn")).unwrap();

        let reply = last_reply(AgentCli::Claude, "sid", &home.0);

        assert_eq!(reply.map(|reply| reply.turn), Some(0));
        assert_eq!(last_reply(AgentCli::Claude, "other", &home.0), None);
        assert_eq!(last_reply(AgentCli::Codex, "sid", &home.0), None);
    }

    #[test]
    fn the_screen_reply_starts_after_the_prompt_echo() {
        let screen = format!("> prompt\n{PROMPT_LAST_LINE}\n\n  resposta\n");

        assert_eq!(screen_reply(&screen).as_deref(), Some("resposta"));
        assert_eq!(screen_reply("só a tela do CLI"), None);
        assert_eq!(screen_reply(&format!("{PROMPT_LAST_LINE}\n  ")), None);
    }

    #[test]
    fn claude_gets_the_role_the_model_the_session_and_the_prompt() {
        let argv = launch_argv(&agent(AgentCli::Claude, Some("opus")), "o prompt", "sid");

        assert_eq!(
            argv,
            [
                "claude",
                "--session-id",
                "sid",
                "--append-system-prompt",
                "Você é o Chief of Staff.",
                "--model",
                "opus",
                "o prompt",
            ]
        );
    }

    #[test]
    fn a_resume_passes_the_session_the_role_and_the_model_again() {
        let argv = resume_argv(&agent(AgentCli::Claude, Some("haiku")), "p", "sid");

        assert_eq!(
            argv,
            [
                "claude",
                "--resume",
                "sid",
                "--append-system-prompt",
                "Você é o Chief of Staff.",
                "--model",
                "haiku",
                "p",
            ]
        );
    }

    #[test]
    fn a_session_exists_only_with_its_transcript() {
        let home = crate::regents::store::TempFolder::new("adapter-has-session");
        let project = home.0.join("projects").join("-tmp-projeto");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("sid.jsonl"), "").unwrap();

        assert!(has_session(AgentCli::Claude, "sid", &home.0));
        assert!(!has_session(AgentCli::Claude, "other", &home.0));
        assert!(!has_session(AgentCli::Codex, "sid", &home.0));
    }

    #[test]
    fn codex_and_agy_sessions_exist_with_their_rollout_or_conversation() {
        let home = crate::regents::store::TempFolder::new("adapter-cli-sessions");
        let day = home.0.join("sessions").join("2026").join("11").join("28");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("rollout-2026-11-28T14-26-27-01a2-ab19.jsonl"), "").unwrap();
        std::fs::create_dir_all(home.0.join("conversations")).unwrap();
        std::fs::write(home.0.join("conversations").join("80b9-0f0c.db"), "").unwrap();

        assert!(has_session(AgentCli::Codex, "01a2-ab19", &home.0));
        assert!(!has_session(AgentCli::Codex, "ab19", &home.0));
        // codex compresses older rollouts.
        std::fs::write(
            day.join("rollout-2026-11-20T09-00-00-77c3-de45.jsonl.zst"),
            "",
        )
        .unwrap();
        assert!(has_session(AgentCli::Codex, "77c3-de45", &home.0));
        // An ID that starts with `-` reads as a CLI flag, even with a rollout.
        std::fs::write(day.join("rollout-2026-11-28T14-26-27---last.jsonl"), "").unwrap();
        assert!(!has_session(AgentCli::Codex, "--last", &home.0));
        assert!(is_plain_session_id("01a2-ab19"));
        assert!(!is_plain_session_id("-x"));
        assert!(!is_plain_session_id("a/b"));
        assert!(has_session(AgentCli::Agy, "80b9-0f0c", &home.0));
        assert!(!has_session(
            AgentCli::Agy,
            "../conversations/80b9-0f0c",
            &home.0
        ));
        assert!(!has_session(AgentCli::Agy, "", &home.0));
    }

    #[test]
    fn the_resume_prompt_carries_the_reply_and_only_the_new_messages() {
        let reply = message(7, "e o resto?");
        let new = [message(6, "nova"), reply.clone()];

        let prompt = resume_prompt(&reply, &new, None);

        assert!(
            prompt.contains("(rafael, humano):\ne o resto?\n"),
            "{prompt}"
        );
        let first = prompt.find("[6] rafael, humano: nova").unwrap();
        let second = prompt.find("[7] rafael, humano: e o resto?").unwrap();
        assert!(first < second, "{prompt}");
        assert!(prompt.contains("regents channel post geral"), "{prompt}");
        assert!(
            prompt.trim_end().ends_with(PROMPT_LAST_LINE),
            "the screen reply starts after its echo: {prompt}"
        );
    }

    #[test]
    fn claude_without_a_model_uses_its_default() {
        let argv = launch_argv(&agent(AgentCli::Claude, None), "p", "sid");

        assert!(!argv.contains(&"--model".to_owned()), "{argv:?}");
        assert_eq!(argv.last().map(String::as_str), Some("p"));
    }

    // critério 22.3: codex takes the role as TOML developer_instructions,
    // the model with -m, and the prompt last; a resume names the session.
    #[test]
    fn codex_gets_the_role_the_model_and_the_prompt_and_resumes_by_id() {
        let mut codex = agent(AgentCli::Codex, Some("gpt-5.5"));
        codex.role = "Papel com \"aspas\"\ne linha".into();

        let launch = launch_argv(&codex, "o prompt", "ignorado");
        let resume = resume_argv(&codex, "p", "sid");

        let role = format!(
            "developer_instructions={}",
            toml::Value::String(codex.role.clone())
        );
        assert_eq!(launch, ["codex", "-c", &role, "-m", "gpt-5.5", "o prompt"]);
        assert_eq!(
            resume,
            ["codex", "resume", "-c", &role, "-m", "gpt-5.5", "sid", "p"]
        );
        let parsed: toml::Table = toml::from_str(&launch[2]).unwrap();
        assert_eq!(
            parsed["developer_instructions"].as_str(),
            Some(codex.role.as_str())
        );
        codex.role.clear();
        codex.model = None;
        assert_eq!(launch_argv(&codex, "p", "sid"), ["codex", "p"]);
    }

    // critério 22.3: agy takes the role from its custom agent file, the model
    // with --model, the prompt with --prompt-interactive.
    #[test]
    fn agy_gets_its_custom_agent_the_model_and_the_prompt_and_resumes_by_id() {
        let agy = agent(AgentCli::Agy, Some("gemini-3-pro"));

        assert_eq!(
            launch_argv(&agy, "o prompt", "ignorado"),
            [
                "agy",
                "--agent",
                "regents-chief",
                "--model",
                "gemini-3-pro",
                "--prompt-interactive",
                "o prompt",
            ]
        );
        assert_eq!(
            resume_argv(&agy, "p", "sid")[..5],
            ["agy", "--conversation", "sid", "--agent", "regents-chief"]
        );
        let (path, text) = agy_role_file(&agy).unwrap();
        assert_eq!(path, Path::new(".agents/agents/regents-chief.md"));
        assert!(text.starts_with("---\nname: regents-chief\n"), "{text}");
        assert!(text.contains("\nmainAgent: true\n"), "{text}");
        assert!(text.ends_with("---\nVocê é o Chief of Staff.\n"), "{text}");
        let mut plain = agent(AgentCli::Agy, None);
        plain.role.clear();
        assert_eq!(agy_role_file(&plain), None);
        assert_eq!(
            launch_argv(&plain, "p", "s"),
            ["agy", "--prompt-interactive", "p"]
        );
        assert_eq!(agy_role_file(&agent(AgentCli::Claude, None)), None);
    }

    // critério 26.1: a direct conversation starts each CLI with the role and
    // the model of the agent and no prompt.
    #[test]
    fn an_empty_prompt_starts_each_cli_without_a_prompt() {
        let claude = launch_argv(&agent(AgentCli::Claude, Some("opus")), "", "sid");
        let codex = launch_argv(&agent(AgentCli::Codex, None), "", "sid");
        let agy = launch_argv(&agent(AgentCli::Agy, None), "", "sid");

        assert_eq!(
            claude.last().map(String::as_str),
            Some("opus"),
            "{claude:?}"
        );
        assert!(
            claude.contains(&"--append-system-prompt".to_owned()),
            "{claude:?}"
        );
        assert_eq!(codex[..2], ["codex", "-c"], "{codex:?}");
        assert!(
            codex.last().unwrap().starts_with("developer_instructions="),
            "{codex:?}"
        );
        assert_eq!(agy, ["agy", "--agent", "regents-chief"]);
    }

    // critério 23.1 e 23.2: auto adds the no-approval flag of each CLI to
    // the launch and to the resume; default adds no flag.
    #[test]
    fn auto_approval_adds_the_flag_of_each_cli_and_default_adds_none() {
        let flags = [
            (AgentCli::Claude, "--dangerously-skip-permissions"),
            (
                AgentCli::Codex,
                "--dangerously-bypass-approvals-and-sandbox",
            ),
            (AgentCli::Agy, "--dangerously-skip-permissions"),
        ];
        for (cli, flag) in flags {
            let mut definition = agent(cli, None);
            let default = [
                launch_argv(&definition, "p", "sid"),
                resume_argv(&definition, "p", "sid"),
            ];
            definition.approval = Approval::Auto;
            for (plain, auto) in default.into_iter().zip([
                launch_argv(&definition, "p", "sid"),
                resume_argv(&definition, "p", "sid"),
            ]) {
                assert!(
                    !plain.iter().any(|arg| arg.contains("dangerously")),
                    "{plain:?}"
                );
                let mut without = auto.clone();
                without.retain(|arg| arg != flag);
                assert_eq!(without, plain, "only {flag} is new: {auto:?}");
                assert_eq!(auto.len(), plain.len() + 1, "{auto:?}");
            }
        }
    }

    // critério 22.3: only claude takes a session ID from Regents.
    #[test]
    fn a_session_id_is_a_version_4_uuid() {
        assert_eq!(new_session_id(AgentCli::Codex), None);
        assert_eq!(new_session_id(AgentCli::Agy), None);
        let first = new_session_id(AgentCli::Claude).unwrap();
        let parts: Vec<&str> = first.split('-').collect();

        assert_eq!(
            parts.iter().map(|part| part.len()).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert!(parts[2].starts_with('4'), "{first}");
        assert!(matches!(&parts[3][..1], "8" | "9" | "a" | "b"), "{first}");
        assert_ne!(Some(first), new_session_id(AgentCli::Claude));
    }

    #[test]
    fn the_prompt_carries_the_mention_and_the_recent_messages_in_order() {
        let mention = message(3, "@chief olá");
        let recent = [message(1, "contexto"), message(2, "mais"), mention.clone()];

        let prompt = initial_prompt(&mention, &recent, None);

        assert!(prompt.contains("#geral"), "{prompt}");
        assert!(
            prompt.contains("(rafael, humano):\n@chief olá\n"),
            "{prompt}"
        );
        let first = prompt.find("[1] rafael, humano: contexto").unwrap();
        let second = prompt.find("[2] rafael, humano: mais").unwrap();
        let third = prompt.find("[3] rafael, humano: @chief olá").unwrap();
        assert!(first < second && second < third, "{prompt}");
        assert!(
            prompt.contains("regents channel read geral --before"),
            "{prompt}"
        );
        assert!(prompt.contains("regents channel post geral"), "{prompt}");
        assert!(prompt.contains(".regents/wiki/index.md"), "{prompt}");
    }

    // nota da #24 na #28: o caminho absoluto da wiki antes da âncora fixa
    #[test]
    fn a_worktree_prompt_points_at_the_absolute_wiki_in_the_line_before_the_last() {
        let mention = message(3, "@dev olá");
        let index = Path::new("/projeto/.regents/wiki/index.md");

        for prompt in [
            initial_prompt(&mention, &[], Some(index)),
            resume_prompt(&mention, &[], Some(index)),
        ] {
            let lines: Vec<&str> = prompt.trim_end().lines().collect();
            assert_eq!(lines.last(), Some(&PROMPT_LAST_LINE), "{prompt}");
            assert!(
                lines[lines.len() - 2].contains("/projeto/.regents/wiki/index.md"),
                "{prompt}"
            );
        }
        assert!(!initial_prompt(&mention, &[], None).contains("worktree"));
    }
}
