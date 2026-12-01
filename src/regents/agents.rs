//! Agent definitions (Regents). Each agent is one Markdown file in
//! `.regents/agents/`: TOML front matter between `+++` lines, then the role.
//!
//! ```text
//! +++
//! name = "chief"
//! cli = "claude"
//! +++
//! Você é o Chief of Staff deste workspace.
//! ```

use std::path::{Path, PathBuf};

use serde::Deserialize;

pub(crate) const AGENTS_DIR: &str = "agents";
const FRONT_MATTER_FENCE: &str = "+++";

/// The agent CLI that a thread of the agent runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum AgentCli {
    Claude,
    Codex,
    Agy,
}

impl AgentCli {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        [Self::Claude, Self::Codex, Self::Agy]
            .into_iter()
            .find(|cli| cli.as_str() == value)
    }
}

/// Where a thread of the agent runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Isolation {
    /// The workspace folder.
    #[default]
    Shared,
    /// A git worktree for each thread.
    Worktree,
}

impl Isolation {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Worktree => "worktree",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        [Self::Shared, Self::Worktree]
            .into_iter()
            .find(|isolation| isolation.as_str() == value)
    }
}

/// How the agent CLI asks for permission.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Approval {
    /// The CLI asks as it does by default.
    #[default]
    Default,
    /// The CLI runs without asking.
    Auto,
}

impl Approval {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "default" => Some(Self::Default),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentDefinition {
    /// The mention target: `@name`.
    pub(crate) name: String,
    pub(crate) cli: AgentCli,
    /// Absent means the default model of the CLI.
    pub(crate) model: Option<String>,
    pub(crate) isolation: Isolation,
    pub(crate) approval: Approval,
    /// The Chief of Staff: it cannot be removed.
    pub(crate) reserved: bool,
    /// The body of the file: the instructions of the agent.
    pub(crate) role: String,
}

/// Unknown keys are ignored, so a file written by a newer Regents still loads.
#[derive(Deserialize)]
struct FrontMatter {
    name: String,
    cli: AgentCli,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    isolation: Isolation,
    #[serde(default)]
    approval: Approval,
    #[serde(default)]
    reserved: bool,
}

/// Parses the text of an agent file.
pub(crate) fn parse(text: &str) -> Result<AgentDefinition, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = text.strip_prefix(FRONT_MATTER_FENCE).and_then(|rest| {
        rest.strip_prefix('\n')
            .or_else(|| rest.strip_prefix("\r\n"))
    }) else {
        return Err(format!(
            "the file must start with a {FRONT_MATTER_FENCE} line"
        ));
    };
    let (front_matter, role) = split_at_fence(rest)
        .ok_or_else(|| format!("the front matter has no closing {FRONT_MATTER_FENCE} line"))?;
    let front: FrontMatter = toml::from_str(front_matter).map_err(|err| err.to_string())?;
    if !is_agent_name(&front.name) {
        return Err(format!(
            "invalid agent name {:?}: use lowercase letters, digits, - and _, starting with a letter",
            front.name
        ));
    }
    Ok(AgentDefinition {
        name: front.name,
        cli: front.cli,
        model: front.model.filter(|model| !model.trim().is_empty()),
        isolation: front.isolation,
        approval: front.approval,
        reserved: front.reserved,
        role: role.trim().to_owned(),
    })
}

/// Splits `text` at the first line that is only the fence.
fn split_at_fence(text: &str) -> Option<(&str, &str)> {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.trim_end() == FRONT_MATTER_FENCE {
            return Some((&text[..offset], &text[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

/// An agent name: a mention target, `[a-z][a-z0-9_-]*`.
fn is_agent_name(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
}

/// The agents of the workspace whose state directory is `state_dir`, sorted
/// by name. A file that does not parse is skipped with a warning, and so is a
/// second file with the same name.
pub(crate) fn list(state_dir: &Path) -> Vec<AgentDefinition> {
    list_files(state_dir)
        .into_iter()
        .map(|(_, agent)| agent)
        .collect()
}

/// [`list`] with the file of each agent.
fn list_files(state_dir: &Path) -> Vec<(PathBuf, AgentDefinition)> {
    let dir = state_dir.join(AGENTS_DIR);
    let mut files: Vec<_> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "md") && path.is_file())
            .collect(),
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(dir = %dir.display(), %err, "cannot read the agent directory");
            }
            return Vec::new();
        }
    };
    files.sort();
    let mut agents: Vec<(PathBuf, AgentDefinition)> = Vec::new();
    for path in files {
        let parsed = std::fs::read_to_string(&path)
            .map_err(|err| err.to_string())
            .and_then(|text| parse(&text));
        match parsed {
            Ok(agent) if agents.iter().any(|(_, other)| other.name == agent.name) => {
                tracing::warn!(path = %path.display(), name = %agent.name, "duplicate agent name; skipped");
            }
            Ok(agent) => agents.push((path, agent)),
            Err(err) => {
                tracing::warn!(path = %path.display(), %err, "invalid agent file; skipped");
            }
        }
    }
    agents.sort_by(|(_, a), (_, b)| a.name.cmp(&b.name));
    agents
}

/// Why an agent cannot be created or removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AgentError {
    Invalid(String),
    AlreadyExists(String),
    NotFound(String),
    /// The agent library has no agent with the name.
    NotInLibrary(String),
    /// The Chief of Staff cannot be removed.
    Reserved(String),
    /// The agent has a queued or active thread.
    Busy(String),
    Storage(String),
}

impl AgentError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "invalid_agent",
            Self::AlreadyExists(_) => "agent_exists",
            Self::NotFound(_) => "agent_not_found",
            Self::NotInLibrary(_) => "agent_not_in_library",
            Self::Reserved(_) => "agent_reserved",
            Self::Busy(_) => "agent_busy",
            Self::Storage(_) => "agent_storage_error",
        }
    }
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Storage(message) => f.write_str(message),
            Self::AlreadyExists(name) => write!(f, "@{name} is already an agent of this workspace"),
            Self::NotFound(name) => write!(f, "@{name} is not an agent of this workspace"),
            Self::NotInLibrary(name) => write!(f, "@{name} is not an agent of the agent library"),
            Self::Reserved(name) => {
                write!(f, "@{name} is the Chief of Staff and cannot be removed")
            }
            Self::Busy(name) => write!(
                f,
                "@{name} has queued or active threads; wait for them to end, then remove it"
            ),
        }
    }
}

/// The fields of a new agent, as a client sends them.
pub(crate) struct NewAgent<'a> {
    pub(crate) name: &'a str,
    pub(crate) cli: &'a str,
    pub(crate) model: Option<&'a str>,
    pub(crate) isolation: Option<&'a str>,
    pub(crate) approval: Option<&'a str>,
    pub(crate) role: &'a str,
}

/// Writes `agents/<name>.md`. A new agent is never reserved: the workspace
/// has one Chief of Staff.
pub(crate) fn create(state_dir: &Path, new: NewAgent<'_>) -> Result<AgentDefinition, AgentError> {
    let invalid =
        |field: &str, value: &str| AgentError::Invalid(format!("invalid {field} {value:?}"));
    let cli = AgentCli::parse(new.cli).ok_or_else(|| invalid("cli", new.cli))?;
    let isolation = match new.isolation {
        Some(value) => Isolation::parse(value).ok_or_else(|| invalid("isolation", value))?,
        None => Isolation::default(),
    };
    let approval = match new.approval {
        Some(value) => Approval::parse(value).ok_or_else(|| invalid("approval", value))?,
        None => Approval::default(),
    };
    let mut front = format!(
        "name = {}\ncli = \"{}\"\nisolation = \"{}\"\n",
        toml::Value::String(new.name.to_owned()),
        cli.as_str(),
        isolation.as_str(),
    );
    if let Some(model) = new.model {
        front.push_str(&format!(
            "model = {}\n",
            toml::Value::String(model.to_owned())
        ));
    }
    if approval == Approval::Auto {
        front.push_str("approval = \"auto\"\n");
    }
    let text = format!(
        "{FRONT_MATTER_FENCE}\n{front}{FRONT_MATTER_FENCE}\n{}\n",
        new.role.trim()
    );
    // Parsing the text validates the name with the same rule as `list`.
    let agent = parse(&text).map_err(AgentError::Invalid)?;
    if list(state_dir).iter().any(|other| other.name == agent.name) {
        return Err(AgentError::AlreadyExists(agent.name));
    }
    let dir = state_dir.join(AGENTS_DIR);
    let storage = |err: std::io::Error| AgentError::Storage(err.to_string());
    std::fs::create_dir_all(&dir).map_err(storage)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(format!("{}.md", agent.name)))
        .map_err(|err| match err.kind() {
            // A file that does not parse can hold the name.
            std::io::ErrorKind::AlreadyExists => AgentError::AlreadyExists(agent.name.clone()),
            _ => storage(err),
        })?;
    std::io::Write::write_all(&mut file, text.as_bytes()).map_err(storage)?;
    Ok(agent)
}

/// Deletes the file of the agent `name`, unless it is the Chief of Staff or
/// has a queued or active thread: a running thread forks or resumes from the
/// definition, and a pending mention of it would end with no answer.
pub(crate) fn remove(state_dir: &Path, name: &str) -> Result<(), AgentError> {
    let (path, agent) = list_files(state_dir)
        .into_iter()
        .find(|(_, agent)| agent.name == name)
        .ok_or_else(|| AgentError::NotFound(name.to_owned()))?;
    if agent.reserved {
        return Err(AgentError::Reserved(agent.name));
    }
    let threads = super::threads::registry(state_dir)
        .list()
        .map_err(|err| AgentError::Storage(err.to_string()))?;
    if threads.iter().any(|thread| {
        thread.agent == agent.name
            && matches!(
                thread.state,
                super::threads::ThreadState::Queued | super::threads::ThreadState::Active
            )
    }) {
        return Err(AgentError::Busy(agent.name));
    }
    std::fs::remove_file(path).map_err(|err| AgentError::Storage(err.to_string()))
}

/// The root of the agent library: its agents are in `<config dir>/agents/`,
/// outside every workspace, in the same file format (ADR-0003).
pub(crate) fn library_root() -> PathBuf {
    crate::config::config_dir()
}

/// Writes a copy of the library agent `name` into the workspace, never a
/// reference (ADR-0003): a later edit of the library does not change it.
pub(crate) fn add_from_library(
    library_root: &Path,
    state_dir: &Path,
    name: &str,
) -> Result<AgentDefinition, AgentError> {
    let Some(agent) = list(library_root)
        .into_iter()
        .find(|agent| agent.name == name)
    else {
        // `list` skips a file that does not parse: name that file in the error.
        // The name is checked before it becomes a path, so `../x` reads nothing.
        if is_agent_name(name) {
            let path = library_root.join(AGENTS_DIR).join(format!("{name}.md"));
            if let Ok(text) = std::fs::read_to_string(&path) {
                parse(&text)
                    .map_err(|err| AgentError::Invalid(format!("{}: {err}", path.display())))?;
            }
        }
        return Err(AgentError::NotInLibrary(name.to_owned()));
    };
    // `create` refuses a name of the workspace and never copies `reserved`.
    create(
        state_dir,
        NewAgent {
            name: &agent.name,
            cli: agent.cli.as_str(),
            model: agent.model.as_deref(),
            isolation: Some(agent.isolation.as_str()),
            approval: (agent.approval == Approval::Auto).then_some("auto"),
            role: &agent.role,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regents::store::TempFolder;

    #[test]
    fn a_definition_reads_its_fields_and_role() {
        let agent = parse(
            "+++\nname = \"reviewer\"\ncli = \"codex\"\nmodel = \"gpt-5\"\nisolation = \"worktree\"\napproval = \"auto\"\n+++\nVocê revisa código.\n\nSeja breve.\n",
        )
        .unwrap();

        assert_eq!(
            agent,
            AgentDefinition {
                name: "reviewer".into(),
                cli: AgentCli::Codex,
                model: Some("gpt-5".into()),
                isolation: Isolation::Worktree,
                approval: Approval::Auto,
                reserved: false,
                role: "Você revisa código.\n\nSeja breve.".into(),
            }
        );
    }

    #[test]
    fn optional_fields_take_their_defaults() {
        let agent = parse("+++\nname = \"a\"\ncli = \"agy\"\nmodel = \"\"\n+++\n").unwrap();

        assert_eq!(agent.model, None);
        assert_eq!(agent.isolation, Isolation::Shared);
        assert_eq!(agent.approval, Approval::Default);
        assert!(!agent.reserved);
        assert_eq!(agent.role, "");
    }

    #[test]
    fn the_scaffolded_chief_of_staff_parses() {
        let root = TempFolder::new("agents-chief");
        crate::regents::folder::open_or_init(&root.0).unwrap();

        let agents = list(&root.0.join(".regents"));

        assert_eq!(agents.len(), 1, "{agents:?}");
        assert_eq!(agents[0].name, "chief");
        assert_eq!(agents[0].cli, AgentCli::Claude);
        assert!(agents[0].reserved);
        assert!(agents[0].role.starts_with("Você é o Chief of Staff"));
    }

    #[test]
    fn invalid_files_are_refused() {
        for text in [
            "name = \"a\"\ncli = \"claude\"\n",
            "+++\nname = \"a\"\ncli = \"claude\"\n",
            "+++\nname = \"a\"\ncli = \"gemini\"\n+++\n",
            "+++\nname = \"A b\"\ncli = \"claude\"\n+++\n",
        ] {
            assert!(parse(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn create_writes_a_file_that_list_reads_and_remove_deletes_it() {
        let folder = TempFolder::new("agents-create");
        let new = |name| NewAgent {
            name,
            cli: "codex",
            model: Some("gpt \"5\""),
            isolation: Some("worktree"),
            approval: Some("auto"),
            role: "Você revisa.",
        };

        let created = create(&folder.0, new("reviewer")).unwrap();

        assert_eq!(list(&folder.0), std::slice::from_ref(&created));
        assert_eq!(created.model.as_deref(), Some("gpt \"5\""));
        assert_eq!(
            (created.isolation, created.approval),
            (Isolation::Worktree, Approval::Auto)
        );
        assert!(!created.reserved);
        assert_eq!(
            create(&folder.0, new("reviewer")).unwrap_err().code(),
            "agent_exists"
        );
        assert_eq!(
            create(&folder.0, new("Mau nome")).unwrap_err().code(),
            "invalid_agent"
        );
        remove(&folder.0, "reviewer").unwrap();
        assert!(list(&folder.0).is_empty());
        assert_eq!(
            remove(&folder.0, "reviewer").unwrap_err().code(),
            "agent_not_found"
        );
    }

    #[test]
    fn an_agent_with_a_queued_or_active_thread_cannot_be_removed() {
        use crate::regents::threads::{registry, NewThread, ThreadOrigin, ThreadState};
        let folder = TempFolder::new("agents-busy");
        let new = NewAgent {
            name: "reviewer",
            cli: "claude",
            model: None,
            isolation: None,
            approval: None,
            role: "",
        };
        create(&folder.0, new).unwrap();
        let now = time::OffsetDateTime::from_unix_timestamp(1_795_802_645).unwrap();
        let threads = registry(&folder.0);
        let thread = threads
            .create(
                NewThread {
                    agent: "reviewer".into(),
                    cli: AgentCli::Claude,
                    origin: ThreadOrigin::Channel,
                    channel: Some("geral".into()),
                    origin_message_id: Some(1),
                    opener_thread_id: None,
                    depth: 1,
                    isolation: Isolation::Shared,
                    session_id: None,
                },
                now,
            )
            .unwrap();

        for state in [ThreadState::Active, ThreadState::Queued] {
            threads.set_state(&thread.id, state, None, now).unwrap();
            let refused = remove(&folder.0, "reviewer").unwrap_err();
            assert_eq!(refused.code(), "agent_busy", "{state:?}");
            assert_eq!(
                refused.to_string(),
                "@reviewer has queued or active threads; wait for them to end, then remove it"
            );
        }
        threads
            .set_state(&thread.id, ThreadState::Done, None, now)
            .unwrap();
        remove(&folder.0, "reviewer").unwrap();
        assert!(list(&folder.0).is_empty());
    }

    // critério 21.4 (núcleo)
    #[test]
    fn the_chief_of_staff_cannot_be_removed() {
        let root = TempFolder::new("agents-remove-chief");
        crate::regents::folder::open_or_init(&root.0).unwrap();
        let state = root.0.join(".regents");

        assert_eq!(
            remove(&state, "chief").unwrap_err().code(),
            "agent_reserved"
        );
        assert_eq!(list(&state).len(), 1);
    }

    #[test]
    fn add_from_library_copies_the_definition_without_the_reserved_flag() {
        let library = TempFolder::new("agents-library");
        let workspace = TempFolder::new("agents-library-workspace");
        let dir = library.0.join(AGENTS_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("boss.md"),
            "+++\nname = \"boss\"\ncli = \"codex\"\nmodel = \"gpt-5\"\nisolation = \"worktree\"\napproval = \"auto\"\nreserved = true\n+++\nVocê decide.\n",
        )
        .unwrap();

        let copied = add_from_library(&library.0, &workspace.0, "boss").unwrap();

        let expected = AgentDefinition {
            reserved: false,
            ..list(&library.0).remove(0)
        };
        assert_eq!(copied, expected);
        assert_eq!(list(&workspace.0), [expected]);
        assert_eq!(
            add_from_library(&library.0, &workspace.0, "ghost")
                .unwrap_err()
                .code(),
            "agent_not_in_library"
        );
        // A library file that does not parse gives `invalid_agent` with its path.
        std::fs::write(
            dir.join("broken.md"),
            "+++\nname = \"broken\"\ncli = \n+++\n",
        )
        .unwrap();
        let broken = add_from_library(&library.0, &workspace.0, "broken").unwrap_err();
        assert_eq!(broken.code(), "invalid_agent");
        assert!(
            broken
                .to_string()
                .contains(&dir.join("broken.md").display().to_string()),
            "{broken}"
        );
    }

    #[test]
    fn list_skips_invalid_and_duplicate_files_and_sorts_by_name() {
        let folder = TempFolder::new("agents-list");
        let state = folder.0.clone();
        let dir = state.join(AGENTS_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let agent = |name: &str| format!("+++\nname = \"{name}\"\ncli = \"claude\"\n+++\n");
        std::fs::write(dir.join("1-zeta.md"), agent("zeta")).unwrap();
        std::fs::write(dir.join("2-alpha.md"), agent("alpha")).unwrap();
        std::fs::write(dir.join("3-copy.md"), agent("zeta")).unwrap();
        std::fs::write(dir.join("4-broken.md"), "no front matter").unwrap();
        std::fs::write(dir.join("notes.txt"), agent("text")).unwrap();

        let names: Vec<String> = list(&state).into_iter().map(|agent| agent.name).collect();

        assert_eq!(names, ["alpha", "zeta"]);
        assert!(list(&state.join("missing")).is_empty());
    }
}
