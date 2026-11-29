use serde::{Deserialize, Serialize};

use super::agents::AgentInfo;
use super::common::{ClientWindowTitleReason, NotificationShowReason};
use super::events::EventEnvelope;
use super::integrations::{
    IntegrationInstallResult, IntegrationTarget, IntegrationUninstallResult,
};
use super::panes::{
    LayoutDescription, PaneEdgesResult, PaneFocusDirectionResult, PaneInfo, PaneLayoutSnapshot,
    PaneMoveResult, PaneNeighborResult, PaneProcessInfo, PaneReadResult, PaneResizeResult,
    PaneSwapResult, PaneTextPoint, PaneTextRange, PaneZoomResult,
};
use super::plugins::{
    InstalledPluginInfo, PluginActionInfo, PluginCommandLogInfo, PluginInvocationContext,
    PluginPaneInfo,
};
use super::server::ServerCapabilities;
use super::session::SessionSnapshot;
use super::tabs::TabInfo;
use super::workspaces::WorkspaceInfo;
use super::worktrees::{WorktreeInfo, WorktreeSourceInfo};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SuccessResponse {
    pub id: String,
    pub result: ResponseResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ErrorResponse {
    pub id: String,
    pub error: ErrorBody,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseResult {
    Pong {
        version: String,
        protocol: u32,
        #[serde(default)]
        capabilities: Option<ServerCapabilities>,
    },
    SessionSnapshot {
        snapshot: Box<SessionSnapshot>,
    },
    WorkspaceInfo {
        workspace: WorkspaceInfo,
    },
    WorkspaceCreated {
        workspace: WorkspaceInfo,
        tab: TabInfo,
        root_pane: PaneInfo,
    },
    WorkspaceList {
        workspaces: Vec<WorkspaceInfo>,
    },
    WorktreeList {
        source: WorktreeSourceInfo,
        worktrees: Vec<WorktreeInfo>,
    },
    WorktreeCreated {
        workspace: WorkspaceInfo,
        tab: TabInfo,
        root_pane: PaneInfo,
        worktree: WorktreeInfo,
    },
    WorktreeOpened {
        workspace: WorkspaceInfo,
        tab: TabInfo,
        root_pane: PaneInfo,
        worktree: WorktreeInfo,
        already_open: bool,
    },
    WorktreeRemoved {
        workspace_id: String,
        path: String,
        forced: bool,
    },
    TabInfo {
        tab: TabInfo,
    },
    TabCreated {
        tab: TabInfo,
        root_pane: PaneInfo,
    },
    TabList {
        tabs: Vec<TabInfo>,
    },
    AgentInfo {
        agent: AgentInfo,
    },
    AgentStarted {
        agent: AgentInfo,
        argv: Vec<String>,
    },
    AgentPrompted {
        agent: AgentInfo,
    },
    AgentList {
        agents: Vec<AgentInfo>,
    },
    AgentView {
        active: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    PaneInfo {
        pane: PaneInfo,
    },
    PaneList {
        panes: Vec<PaneInfo>,
    },
    PaneCurrent {
        pane: PaneInfo,
    },
    PaneSwap {
        swap: PaneSwapResult,
    },
    PaneMove {
        move_result: PaneMoveResult,
    },
    PaneZoom {
        zoom: PaneZoomResult,
    },
    PaneLayout {
        layout: PaneLayoutSnapshot,
    },
    PaneProcessInfo {
        process_info: PaneProcessInfo,
    },
    LayoutExport {
        layout: LayoutDescription,
    },
    LayoutApply {
        layout: LayoutDescription,
    },
    LayoutSplitRatioSet {
        layout: LayoutDescription,
    },
    PaneNeighbor {
        neighbor: PaneNeighborResult,
    },
    PaneEdges {
        edges: PaneEdgesResult,
    },
    PaneFocusDirection {
        focus: PaneFocusDirectionResult,
    },
    PaneResize {
        resize: PaneResizeResult,
    },
    PaneRead {
        read: PaneReadResult,
    },
    PaneSelection {
        pane_id: String,
        text: String,
    },
    PaneCopyMotion {
        pane_id: String,
        cursor: PaneTextPoint,
        content_revision: u64,
    },
    PaneCopySearch {
        pane_id: String,
        content_revision: u64,
        matches: Vec<PaneTextRange>,
        total: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_global: Option<u64>,
    },
    AgentExplain {
        explain: serde_json::Value,
    },
    SubscriptionStarted {},
    WaitMatched {
        event: EventEnvelope,
    },
    OutputMatched {
        pane_id: String,
        revision: u64,
        matched_line: Option<String>,
        read: PaneReadResult,
    },
    NotificationShow {
        shown: bool,
        reason: NotificationShowReason,
    },
    ClientWindowTitle {
        changed: bool,
        reason: ClientWindowTitleReason,
    },
    IntegrationList {
        integrations: Vec<super::integrations::IntegrationInfo>,
    },
    IntegrationInstall {
        target: IntegrationTarget,
        details: IntegrationInstallResult,
    },
    IntegrationUninstall {
        target: IntegrationTarget,
        details: IntegrationUninstallResult,
    },
    AgentManifestReload {
        manifests: Vec<AgentManifestInfo>,
    },
    AgentManifestStatus {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_check_unix: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_result: Option<String>,
        manifests: Vec<AgentManifestInfo>,
    },
    PluginLinked {
        plugin: InstalledPluginInfo,
    },
    PluginList {
        plugins: Vec<InstalledPluginInfo>,
    },
    PluginUnlinked {
        plugin_id: String,
        removed: bool,
    },
    PluginEnabled {
        plugin: InstalledPluginInfo,
    },
    PluginDisabled {
        plugin: InstalledPluginInfo,
    },
    PluginActionList {
        actions: Vec<PluginActionInfo>,
    },
    PluginActionInvoked {
        action: PluginActionInfo,
        context: PluginInvocationContext,
        log: PluginCommandLogInfo,
    },
    PaneLinkResolved {
        regions: Vec<super::panes::PaneLinkRegion>,
    },
    PaneLinkActivated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        handled: bool,
    },
    PluginLogList {
        logs: Vec<PluginCommandLogInfo>,
    },
    PluginPaneOpened {
        plugin_pane: PluginPaneInfo,
    },
    PluginPaneFocused {
        plugin_pane: PluginPaneInfo,
    },
    PluginPaneClosed {
        pane_id: String,
    },
    ConfigReload {
        status: crate::config::ConfigReloadStatus,
        diagnostics: Vec<String>,
    },
    /// Acknowledgement for the client-shell surface interest lease. This method is new on the
    /// endpoint protocol, so its revision-bearing result can establish an activation floor.
    ClientShellSurfaceSet {
        active: bool,
        projection_revision: u64,
    },
    Ok {},
    WorkspaceAdded {
        workspace: WorkspaceInfo,
        /// The folder had no `.regents/` and received the initial structure.
        initialized: bool,
        /// The folder was already in the registry.
        already_registered: bool,
    },
    RegisteredWorkspaceList {
        workspaces: Vec<super::workspaces::RegisteredWorkspaceInfo>,
        /// Open workspaces without a folder; `workspace.link` binds one.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        legacy: Vec<super::workspaces::LegacyWorkspaceInfo>,
    },
    WorkspaceLinked {
        workspace: WorkspaceInfo,
        /// The folder had no `.regents/` and received the initial structure.
        initialized: bool,
        /// The folder was already in the registry.
        already_registered: bool,
    },
    /// A disconnected workspace is registered at its new folder.
    WorkspaceRelinked {
        workspace: super::workspaces::RegisteredWorkspaceInfo,
    },
    /// The workspace left the registry; its folder is unchanged.
    WorkspaceRemoved {
        workspace: super::workspaces::RegisteredWorkspaceInfo,
    },
    ChannelMessagePosted {
        workspace_id: String,
        message: super::channels::ChannelMessageInfo,
    },
    ChannelMessages {
        workspace_id: String,
        channel: String,
        messages: Vec<super::channels::ChannelMessageInfo>,
    },
    ThreadList {
        workspace_id: String,
        threads: Vec<super::threads::ThreadInfo>,
    },
    /// `thread.get`: the thread and its delegation chain (#18), from the
    /// thread that a human opened to `thread` itself.
    ThreadInfo {
        workspace_id: String,
        thread: super::threads::ThreadInfo,
        chain: Vec<super::threads::ThreadInfo>,
    },
    AgentDefinitionList {
        workspace_id: String,
        agents: Vec<super::threads::AgentDefinitionInfo>,
    },
    AgentDefinitionCreated {
        workspace_id: String,
        agent: super::threads::AgentDefinitionInfo,
    },
    AgentDefinitionRemoved {
        workspace_id: String,
        name: String,
    },
    /// The agents of the global agent library, outside every workspace.
    AgentDefinitionLibraryList {
        agents: Vec<super::threads::AgentDefinitionInfo>,
    },
    ChannelCreated {
        workspace_id: String,
        channel: String,
    },
    /// A source is in the wiki: `path` is relative to `.regents/wiki/`,
    /// for example `raw/notas.pdf`. `url` is present for a pending URL
    /// source.
    WikiSourceAdded {
        workspace_id: String,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// The result of the wiki lint. `message_id` is the report in `#geral`,
    /// absent when the wiki has no problems and nothing was posted.
    WikiLinted {
        workspace_id: String,
        problems: Vec<super::wiki::WikiLintProblem>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<u64>,
    },
    /// The channel `from` is now `channel`, with the same history.
    ChannelRenamed {
        workspace_id: String,
        from: String,
        channel: String,
    },
    /// The default agent of a channel changed. `default_agent` is absent
    /// when the channel now has none.
    ChannelDefaultAgentSet {
        workspace_id: String,
        channel: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_agent: Option<String>,
    },
    /// The chat pane of a channel has focus. `opened` is false when the
    /// channel was already open in the workspace layout.
    ChannelOpened {
        workspace_id: String,
        channel: String,
        opened: bool,
        pane: super::panes::PaneInfo,
    },
    /// The decision of a thread about its pending mention: `decision` is
    /// `accepted`, `forked` or `timed_out`. `fork_thread_id` is the thread
    /// that took the mention after a fork or a timeout.
    ThreadMentionDecided {
        workspace_id: String,
        thread_id: String,
        message_id: u64,
        decision: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fork_thread_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentManifestInfo {
    pub agent: String,
    pub source: String,
    pub source_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_remote_version: Option<String>,
    pub local_override_shadowing_remote: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_update_result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_update_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_last_checked_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}
