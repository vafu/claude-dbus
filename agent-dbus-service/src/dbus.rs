use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::OnceLock;

use tracing::{debug, warn};
use zbus::names::OwnedInterfaceName;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};
use zbus::{interface, object_server::SignalEmitter};

use crate::request_broker::global_request_broker;
use crate::types::SessionState;
use agent_dbus_core::constants::{BUS_NAME, ROOT_PATH, SESSION_INTERFACE};
use agent_dbus_core::path::session_path;

const MAX_PENDING_REQUESTS_PER_SESSION: usize = 4;
const OBJECT_MANAGER_INTERFACE: &str = "org.freedesktop.DBus.ObjectManager";

type ManagedObjects =
    HashMap<OwnedObjectPath, HashMap<OwnedInterfaceName, HashMap<String, OwnedValue>>>;

#[derive(Clone, Debug, Eq, PartialEq)]
struct SessionOrigin {
    agent_name: String,
    session_id: String,
    app_instance_id: String,
    window_id: String,
    is_subagent: bool,
}

/// Lists live top-level sessions this new session supersedes.
///
/// `/clear` starts a fresh session in the same terminal without ending the old
/// one, so the old object can keep re-claiming the window/app-instance
/// relation. A new top-level session on the same transport replaces those.
pub(crate) async fn superseded_sessions(
    conn: &zbus::Connection,
    agent_name: &str,
    session_id: &str,
    app_instance_id: Option<&str>,
    window_id: Option<&str>,
) -> Vec<(String, String)> {
    let Ok(origins) = live_session_origins(conn).await else {
        return Vec::new();
    };
    superseded_origins(&origins, agent_name, session_id, app_instance_id, window_id)
}

fn superseded_origins(
    origins: &[SessionOrigin],
    agent_name: &str,
    session_id: &str,
    app_instance_id: Option<&str>,
    window_id: Option<&str>,
) -> Vec<(String, String)> {
    if app_instance_id.is_none() && window_id.is_none() {
        return Vec::new();
    }
    origins
        .iter()
        .filter(|origin| !origin.is_subagent)
        .filter(|origin| origin.agent_name != agent_name || origin.session_id != session_id)
        .filter(|origin| transport_matches(origin, app_instance_id, window_id))
        .map(|origin| (origin.agent_name.clone(), origin.session_id.clone()))
        .collect()
}

fn transport_matches(
    origin: &SessionOrigin,
    app_instance_id: Option<&str>,
    window_id: Option<&str>,
) -> bool {
    let app_matches = app_instance_id
        .is_none_or(|app| !origin.app_instance_id.is_empty() && origin.app_instance_id == app);
    let window_matches =
        window_id.is_none_or(|window| !origin.window_id.is_empty() && origin.window_id == window);
    app_matches && window_matches
}

async fn live_session_origins(conn: &zbus::Connection) -> zbus::Result<Vec<SessionOrigin>> {
    let proxy = zbus::Proxy::new(conn, BUS_NAME, ROOT_PATH, OBJECT_MANAGER_INTERFACE).await?;
    let objects: ManagedObjects = proxy.call("GetManagedObjects", &()).await?;
    Ok(objects
        .into_values()
        .filter_map(|interfaces| {
            interfaces
                .into_iter()
                .find(|(interface, _)| interface.as_str() == SESSION_INTERFACE)
                .map(|(_, properties)| properties)
        })
        .filter_map(|properties| {
            Some(SessionOrigin {
                agent_name: managed_string(&properties, "AgentName")?,
                session_id: managed_string(&properties, "SessionId")?,
                app_instance_id: managed_string(&properties, "AppInstanceId").unwrap_or_default(),
                window_id: managed_string(&properties, "WindowId").unwrap_or_default(),
                is_subagent: managed_bool(&properties, "IsSubagent").unwrap_or(false),
            })
        })
        .collect())
}

fn managed_string(properties: &HashMap<String, OwnedValue>, name: &str) -> Option<String> {
    String::try_from(properties.get(name)?.clone()).ok()
}

fn managed_bool(properties: &HashMap<String, OwnedValue>, name: &str) -> Option<bool> {
    bool::try_from(properties.get(name)?.clone()).ok()
}

/// Serialises the "does this session object exist yet, and if not publish it"
/// step. Hook connections are handled concurrently, so without this two hooks
/// for a new session could both decide to create it and one update would be
/// dropped on the floor.
fn session_create_lock() -> &'static tokio::sync::Mutex<()> {
    static SESSION_CREATE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    SESSION_CREATE_LOCK.get_or_init(Default::default)
}

pub(crate) async fn session_exists(
    conn: &zbus::Connection,
    path: &zbus::zvariant::ObjectPath<'_>,
) -> bool {
    conn.object_server()
        .interface::<_, SessionObject>(path)
        .await
        .is_ok()
}

pub struct PendingRequest {
    pub id: String,
    /// Tool this request is gating, when it came from a tool-permission hook.
    /// Lets a later `PostToolUse` for the same tool retire the request: the
    /// agent only runs the tool once the prompt has been answered, and it may
    /// have been answered in the agent's own UI rather than through us.
    pub tool_name: String,
    pub prompt: String,
    pub detail_kind: String,
    pub detail_text: String,
    pub options: Vec<String>,
    pub option_descriptions: Vec<String>,
}

pub struct SessionObject {
    pub session_id: String,
    pub agent_name: String,
    pub app_instance_id: String,
    pub window_id: String,
    pub is_subagent: bool,
    pub parent_session_id: String,
    pub agent_nickname: String,
    pub agent_role: String,
    pub session_title: String,
    pub state: SessionState,
    pub task_complete: bool,
    pub waiting_task_count: u32,
    pub requires_attention: bool,
    pub context_pct: f64,
    pub model_name: String,
    pub provider_id: String,
    pub reasoning_effort: String,
    pub token_usage: agent_dbus_core::telemetry::TokenUsage,
    pub last_token_usage: agent_dbus_core::telemetry::TokenUsage,
    pub usage_epoch: u64,
    pub usage_revision: u64,
    pub(crate) usage_events: std::collections::HashSet<String>,
    pub(crate) usage_order: VecDeque<String>,
    pub cwd: String,
    pub cost_usd: f64,
    pub five_hour_usage_pct: f64,
    pub five_hour_resets_at: u64,
    pub seven_day_usage_pct: f64,
    pub seven_day_resets_at: u64,
    pub pending_requests: VecDeque<PendingRequest>,
    attention_reasons: BTreeSet<String>,
}

#[derive(PartialEq)]
struct SessionSnapshot {
    session_id: String,
    agent_name: String,
    app_instance_id: String,
    window_id: String,
    is_subagent: bool,
    parent_session_id: String,
    agent_nickname: String,
    agent_role: String,
    session_title: String,
    state: SessionState,
    task_complete: bool,
    waiting_task_count: u32,
    requires_attention: bool,
    attention_reasons: Vec<String>,
    context_pct: f64,
    model_name: String,
    provider_id: String,
    reasoning_effort: String,
    token_usage: agent_dbus_core::telemetry::TokenUsage,
    last_token_usage: agent_dbus_core::telemetry::TokenUsage,
    usage_epoch: u64,
    usage_revision: u64,
    cwd: String,
    cost_usd: f64,
    five_hour_usage_pct: f64,
    five_hour_resets_at: u64,
    seven_day_usage_pct: f64,
    seven_day_resets_at: u64,
    pending_prompt: String,
    pending_detail_kind: String,
    pending_detail_text: String,
    pending_options: Vec<String>,
    pending_count: usize,
    pending_request_ids: Vec<String>,
    pending_prompts: Vec<String>,
    pending_detail_kinds: Vec<String>,
    pending_detail_texts: Vec<String>,
    pending_options_list: Vec<Vec<String>>,
    pending_option_descriptions: Vec<String>,
    pending_option_descriptions_list: Vec<Vec<String>>,
}

impl Default for SessionObject {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            agent_name: String::new(),
            app_instance_id: String::new(),
            window_id: String::new(),
            is_subagent: false,
            parent_session_id: String::new(),
            agent_nickname: String::new(),
            agent_role: String::new(),
            session_title: String::new(),
            state: SessionState::NoSession,
            task_complete: false,
            waiting_task_count: 0,
            requires_attention: false,
            context_pct: 0.0,
            model_name: String::new(),
            provider_id: String::new(),
            reasoning_effort: "unknown".to_owned(),
            token_usage: Default::default(),
            last_token_usage: Default::default(),
            usage_epoch: 0,
            usage_revision: 0,
            usage_events: Default::default(),
            usage_order: Default::default(),
            cwd: String::new(),
            cost_usd: 0.0,
            five_hour_usage_pct: 0.0,
            five_hour_resets_at: 0,
            seven_day_usage_pct: 0.0,
            seven_day_resets_at: 0,
            pending_requests: VecDeque::new(),
            attention_reasons: BTreeSet::new(),
        }
    }
}

impl SessionObject {
    pub fn new(agent_name: &str, session_id: &str) -> Self {
        Self {
            session_id: session_id.to_string(),
            agent_name: agent_name.to_string(),
            ..Self::default()
        }
    }

    pub fn pending_prompt_value(&self) -> &str {
        self.pending_requests
            .front()
            .map(|request| request.prompt.as_str())
            .unwrap_or("")
    }

    pub fn pending_options_value(&self) -> Vec<&str> {
        self.pending_requests
            .front()
            .map(|request| request.options.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    pub fn pending_detail_kind_value(&self) -> &str {
        self.pending_requests
            .front()
            .map(|request| request.detail_kind.as_str())
            .unwrap_or("")
    }

    pub fn pending_detail_text_value(&self) -> &str {
        self.pending_requests
            .front()
            .map(|request| request.detail_text.as_str())
            .unwrap_or("")
    }

    pub fn pending_option_descriptions_value(&self) -> Vec<&str> {
        self.pending_requests
            .front()
            .map(|request| {
                request
                    .option_descriptions
                    .iter()
                    .map(String::as_str)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn pending_request_ids_value(&self) -> Vec<&str> {
        self.pending_requests
            .iter()
            .map(|request| request.id.as_str())
            .collect()
    }

    pub fn pending_prompts_value(&self) -> Vec<&str> {
        self.pending_requests
            .iter()
            .map(|request| request.prompt.as_str())
            .collect()
    }

    pub fn pending_detail_kinds_value(&self) -> Vec<&str> {
        self.pending_requests
            .iter()
            .map(|request| request.detail_kind.as_str())
            .collect()
    }

    pub fn pending_detail_texts_value(&self) -> Vec<&str> {
        self.pending_requests
            .iter()
            .map(|request| request.detail_text.as_str())
            .collect()
    }

    pub fn pending_options_list_value(&self) -> Vec<Vec<&str>> {
        self.pending_requests
            .iter()
            .map(|request| request.options.iter().map(String::as_str).collect())
            .collect()
    }

    pub fn pending_option_descriptions_list_value(&self) -> Vec<Vec<&str>> {
        self.pending_requests
            .iter()
            .map(|request| {
                request
                    .option_descriptions
                    .iter()
                    .map(String::as_str)
                    .collect()
            })
            .collect()
    }

    pub fn attention_reasons_value(&self) -> Vec<&str> {
        let mut reasons = Vec::new();
        if !self.pending_requests.is_empty() {
            reasons.push("pending-request");
        }
        reasons.extend(self.attention_reasons.iter().map(String::as_str));
        reasons
    }

    fn snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            session_id: self.session_id.clone(),
            agent_name: self.agent_name.clone(),
            app_instance_id: self.app_instance_id.clone(),
            window_id: self.window_id.clone(),
            is_subagent: self.is_subagent,
            parent_session_id: self.parent_session_id.clone(),
            agent_nickname: self.agent_nickname.clone(),
            agent_role: self.agent_role.clone(),
            session_title: self.session_title.clone(),
            state: self.state.clone(),
            task_complete: self.task_complete,
            waiting_task_count: self.waiting_task_count,
            requires_attention: self.requires_attention,
            attention_reasons: self
                .attention_reasons_value()
                .into_iter()
                .map(str::to_string)
                .collect(),
            context_pct: self.context_pct,
            model_name: self.model_name.clone(),
            provider_id: self.provider_id.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            token_usage: self.token_usage.clone(),
            last_token_usage: self.last_token_usage.clone(),
            usage_epoch: self.usage_epoch,
            usage_revision: self.usage_revision,
            cwd: self.cwd.clone(),
            cost_usd: self.cost_usd,
            five_hour_usage_pct: self.five_hour_usage_pct,
            five_hour_resets_at: self.five_hour_resets_at,
            seven_day_usage_pct: self.seven_day_usage_pct,
            seven_day_resets_at: self.seven_day_resets_at,
            pending_prompt: self.pending_prompt_value().to_string(),
            pending_detail_kind: self.pending_detail_kind_value().to_string(),
            pending_detail_text: self.pending_detail_text_value().to_string(),
            pending_options: self
                .pending_options_value()
                .into_iter()
                .map(str::to_string)
                .collect(),
            pending_count: self.pending_requests.len(),
            pending_request_ids: self
                .pending_request_ids_value()
                .into_iter()
                .map(str::to_string)
                .collect(),
            pending_prompts: self
                .pending_prompts_value()
                .into_iter()
                .map(str::to_string)
                .collect(),
            pending_detail_kinds: self
                .pending_detail_kinds_value()
                .into_iter()
                .map(str::to_string)
                .collect(),
            pending_detail_texts: self
                .pending_detail_texts_value()
                .into_iter()
                .map(str::to_string)
                .collect(),
            pending_options_list: self
                .pending_options_list_value()
                .into_iter()
                .map(|options| options.into_iter().map(str::to_string).collect())
                .collect(),
            pending_option_descriptions: self
                .pending_option_descriptions_value()
                .into_iter()
                .map(str::to_string)
                .collect(),
            pending_option_descriptions_list: self
                .pending_option_descriptions_list_value()
                .into_iter()
                .map(|descriptions| descriptions.into_iter().map(str::to_string).collect())
                .collect(),
        }
    }

    fn take_pending_response(&mut self, request_id: Option<&str>) -> Option<String> {
        let request = match request_id {
            Some(request_id) => {
                let index = self
                    .pending_requests
                    .iter()
                    .position(|request| request.id == request_id)?;
                self.pending_requests.remove(index)?
            }
            None => self.pending_requests.pop_front()?,
        };
        self.refresh_requires_attention();
        Some(request.id)
    }

    pub fn push_pending_request(&mut self, request: PendingRequest) -> bool {
        if self.pending_requests.len() >= MAX_PENDING_REQUESTS_PER_SESSION {
            return false;
        }
        self.pending_requests.push_back(request);
        self.refresh_requires_attention();
        true
    }

    pub fn remove_pending_request(&mut self, request_id: &str) -> bool {
        let Some(index) = self
            .pending_requests
            .iter()
            .position(|request| request.id == request_id)
        else {
            return false;
        };
        self.pending_requests.remove(index);
        self.refresh_requires_attention();
        true
    }

    pub fn cancel_pending_requests(&mut self) -> usize {
        let requests = std::mem::take(&mut self.pending_requests);
        self.attention_reasons.clear();
        self.refresh_requires_attention();
        let count = requests.len();
        for request in requests {
            global_request_broker().cancel(&request.id);
        }
        count
    }

    /// Cancels pending requests gating `tool_name`, leaving any others alone.
    ///
    /// Used when a tool completes: agents can run several tools concurrently, so
    /// a blanket cancel here would retire prompts that are still genuinely
    /// waiting.
    pub fn cancel_pending_requests_for_tool(&mut self, tool_name: &str) -> usize {
        if tool_name.is_empty() {
            return 0;
        }
        let mut cancelled = Vec::new();
        self.pending_requests.retain(|request| {
            if request.tool_name == tool_name {
                cancelled.push(request.id.clone());
                false
            } else {
                true
            }
        });
        self.refresh_requires_attention();
        for request_id in &cancelled {
            global_request_broker().cancel(request_id);
        }
        cancelled.len()
    }

    pub fn set_attention_reason(&mut self, reason: impl Into<String>) {
        let reason = reason.into();
        if !reason.is_empty() {
            self.attention_reasons.insert(reason);
        }
        self.refresh_requires_attention();
    }

    pub fn clear_attention_reason(&mut self, reason: &str) {
        self.attention_reasons.remove(reason);
        self.refresh_requires_attention();
    }

    pub fn clear_attention_reasons(&mut self) {
        self.attention_reasons.clear();
        self.refresh_requires_attention();
    }

    pub fn refresh_requires_attention(&mut self) {
        self.requires_attention =
            !self.pending_requests.is_empty() || !self.attention_reasons.is_empty();
    }

    pub async fn emit_pending_changed(&self, emitter: &SignalEmitter<'_>) -> zbus::Result<()> {
        self.requires_attention_changed(emitter).await?;
        self.attention_reasons_changed(emitter).await?;
        self.pending_prompt_changed(emitter).await?;
        self.pending_detail_kind_changed(emitter).await?;
        self.pending_detail_text_changed(emitter).await?;
        self.pending_options_changed(emitter).await?;
        self.pending_count_changed(emitter).await?;
        self.pending_request_ids_changed(emitter).await?;
        self.pending_prompts_changed(emitter).await?;
        self.pending_detail_kinds_changed(emitter).await?;
        self.pending_detail_texts_changed(emitter).await?;
        self.pending_options_list_changed(emitter).await?;
        self.pending_option_descriptions_changed(emitter).await?;
        self.pending_option_descriptions_list_changed(emitter)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending_request(id: &str) -> PendingRequest {
        pending_request_for_tool(id, "")
    }

    fn pending_request_for_tool(id: &str, tool_name: &str) -> PendingRequest {
        PendingRequest {
            id: id.to_string(),
            tool_name: tool_name.to_string(),
            prompt: format!("prompt {id}"),
            detail_kind: "text".to_string(),
            detail_text: format!("detail {id}"),
            options: vec!["Allow".to_string(), "Deny".to_string()],
            option_descriptions: vec![
                "Allow this request".to_string(),
                "Deny this request".to_string(),
            ],
        }
    }

    #[test]
    fn pending_requests_are_fifo_for_legacy_response() {
        let mut session = SessionObject::new("codex", "session-1");
        let first = pending_request("req-1");
        let second = pending_request("req-2");
        session.push_pending_request(first);
        session.push_pending_request(second);

        let request_id = session.take_pending_response(None);

        assert_eq!(request_id.as_deref(), Some("req-1"));
        assert_eq!(session.pending_request_ids_value(), vec!["req-2"]);
        assert!(session.requires_attention);
    }

    #[test]
    fn pending_requests_can_be_removed_by_id() {
        let mut session = SessionObject::new("codex", "session-1");
        let first = pending_request("req-1");
        let second = pending_request("req-2");
        session.push_pending_request(first);
        session.push_pending_request(second);

        let request_id = session.take_pending_response(Some("req-2"));

        assert_eq!(request_id.as_deref(), Some("req-2"));
        assert_eq!(session.pending_request_ids_value(), vec!["req-1"]);
        assert!(session.requires_attention);
    }

    #[test]
    fn pending_detail_values_track_oldest_and_all_requests() {
        let mut session = SessionObject::new("codex", "session-1");
        let first = pending_request("req-1");
        let second = pending_request("req-2");
        session.push_pending_request(first);
        session.push_pending_request(second);

        assert_eq!(session.pending_detail_kind_value(), "text");
        assert_eq!(session.pending_detail_text_value(), "detail req-1");
        assert_eq!(session.pending_detail_kinds_value(), vec!["text", "text"]);
        assert_eq!(
            session.pending_detail_texts_value(),
            vec!["detail req-1", "detail req-2"]
        );
    }

    #[test]
    fn cancel_pending_requests_clears_attention() {
        let mut session = SessionObject::new("codex", "session-1");
        let request = pending_request("req-1");
        session.push_pending_request(request);

        assert_eq!(session.cancel_pending_requests(), 1);

        assert!(session.pending_requests.is_empty());
        assert!(!session.requires_attention);
    }

    #[test]
    fn cancelling_for_a_tool_leaves_other_tools_waiting() {
        let mut session = SessionObject::new("claude", "session-1");
        session.push_pending_request(pending_request_for_tool("req-1", "AskUserQuestion"));
        session.push_pending_request(pending_request_for_tool("req-2", "Bash"));

        assert_eq!(
            session.cancel_pending_requests_for_tool("AskUserQuestion"),
            1
        );
        assert_eq!(session.pending_request_ids_value(), vec!["req-2"]);
        // Still asking for attention on behalf of the request that remains.
        assert!(session.requires_attention);

        assert_eq!(session.cancel_pending_requests_for_tool("Bash"), 1);
        assert!(session.pending_requests.is_empty());
        assert!(!session.requires_attention);
    }

    #[test]
    fn cancelling_for_an_unknown_tool_keeps_every_request() {
        let mut session = SessionObject::new("claude", "session-1");
        session.push_pending_request(pending_request_for_tool("req-1", "AskUserQuestion"));

        assert_eq!(session.cancel_pending_requests_for_tool(""), 0);
        assert_eq!(session.cancel_pending_requests_for_tool("Bash"), 0);
        assert_eq!(session.pending_request_ids_value(), vec!["req-1"]);
        assert!(session.requires_attention);
    }

    #[test]
    fn cancelling_every_request_drops_attention() {
        let mut session = SessionObject::new("claude", "session-1");
        session.push_pending_request(pending_request_for_tool("req-1", "AskUserQuestion"));
        session.set_attention_reason("plan-mode-prompt");
        assert!(session.requires_attention);

        assert_eq!(session.cancel_pending_requests(), 1);
        assert!(!session.requires_attention);
        assert!(session.attention_reasons_value().is_empty());
    }

    #[test]
    fn attention_reasons_include_pending_requests_and_nonblocking_reasons() {
        let mut session = SessionObject::new("codex", "session-1");
        let request = pending_request("req-1");

        session.push_pending_request(request);
        session.set_attention_reason("plan-mode-prompt");

        assert_eq!(
            session.attention_reasons_value(),
            vec!["pending-request", "plan-mode-prompt"]
        );
    }
}

async fn emit_changed_properties(
    iface: &SessionObject,
    emitter: &SignalEmitter<'_>,
    before: &SessionSnapshot,
    after: &SessionSnapshot,
) -> zbus::Result<()> {
    if before.session_id != after.session_id {
        iface.session_id_changed(emitter).await?;
    }
    if before.agent_name != after.agent_name {
        iface.agent_name_changed(emitter).await?;
    }
    if before.app_instance_id != after.app_instance_id {
        iface.app_instance_id_changed(emitter).await?;
    }
    if before.window_id != after.window_id {
        iface.window_id_changed(emitter).await?;
    }
    if before.is_subagent != after.is_subagent {
        iface.is_subagent_changed(emitter).await?;
    }
    if before.parent_session_id != after.parent_session_id {
        iface.parent_session_id_changed(emitter).await?;
    }
    if before.agent_nickname != after.agent_nickname {
        iface.agent_nickname_changed(emitter).await?;
    }
    if before.agent_role != after.agent_role {
        iface.agent_role_changed(emitter).await?;
    }
    if before.session_title != after.session_title {
        iface.session_title_changed(emitter).await?;
    }
    if before.state != after.state {
        iface.state_changed(emitter).await?;
    }
    if before.task_complete != after.task_complete {
        iface.task_complete_changed(emitter).await?;
    }
    if before.waiting_task_count != after.waiting_task_count {
        iface.waiting_task_count_changed(emitter).await?;
    }
    if before.requires_attention != after.requires_attention {
        iface.requires_attention_changed(emitter).await?;
    }
    if before.attention_reasons != after.attention_reasons {
        iface.attention_reasons_changed(emitter).await?;
    }
    if before.context_pct != after.context_pct {
        iface.context_pct_changed(emitter).await?;
    }
    if before.model_name != after.model_name {
        iface.model_name_changed(emitter).await?;
    }
    if before.provider_id != after.provider_id {
        iface.provider_id_changed(emitter).await?;
    }
    if before.reasoning_effort != after.reasoning_effort {
        iface.reasoning_effort_changed(emitter).await?;
    }
    if before.token_usage != after.token_usage {
        iface.token_usage_changed(emitter).await?;
    }
    if before.last_token_usage != after.last_token_usage {
        iface.last_token_usage_changed(emitter).await?;
    }
    if before.usage_epoch != after.usage_epoch {
        iface.usage_epoch_changed(emitter).await?;
    }
    if before.usage_revision != after.usage_revision {
        iface.usage_revision_changed(emitter).await?;
    }
    if before.cwd != after.cwd {
        iface.cwd_changed(emitter).await?;
    }
    if before.cost_usd != after.cost_usd {
        iface.cost_usd_changed(emitter).await?;
    }
    if before.five_hour_usage_pct != after.five_hour_usage_pct {
        iface.five_hour_usage_pct_changed(emitter).await?;
    }
    if before.five_hour_resets_at != after.five_hour_resets_at {
        iface.five_hour_resets_at_changed(emitter).await?;
    }
    if before.seven_day_usage_pct != after.seven_day_usage_pct {
        iface.seven_day_usage_pct_changed(emitter).await?;
    }
    if before.seven_day_resets_at != after.seven_day_resets_at {
        iface.seven_day_resets_at_changed(emitter).await?;
    }
    if before.pending_prompt != after.pending_prompt {
        iface.pending_prompt_changed(emitter).await?;
    }
    if before.pending_detail_kind != after.pending_detail_kind {
        iface.pending_detail_kind_changed(emitter).await?;
    }
    if before.pending_detail_text != after.pending_detail_text {
        iface.pending_detail_text_changed(emitter).await?;
    }
    if before.pending_options != after.pending_options {
        iface.pending_options_changed(emitter).await?;
    }
    if before.pending_count != after.pending_count {
        iface.pending_count_changed(emitter).await?;
    }
    if before.pending_request_ids != after.pending_request_ids {
        iface.pending_request_ids_changed(emitter).await?;
    }
    if before.pending_prompts != after.pending_prompts {
        iface.pending_prompts_changed(emitter).await?;
    }
    if before.pending_detail_kinds != after.pending_detail_kinds {
        iface.pending_detail_kinds_changed(emitter).await?;
    }
    if before.pending_detail_texts != after.pending_detail_texts {
        iface.pending_detail_texts_changed(emitter).await?;
    }
    if before.pending_options_list != after.pending_options_list {
        iface.pending_options_list_changed(emitter).await?;
    }
    if before.pending_option_descriptions != after.pending_option_descriptions {
        iface.pending_option_descriptions_changed(emitter).await?;
    }
    if before.pending_option_descriptions_list != after.pending_option_descriptions_list {
        iface
            .pending_option_descriptions_list_changed(emitter)
            .await?;
    }
    Ok(())
}

#[interface(name = "io.github.AgentDBus1.Session")]
impl SessionObject {
    #[zbus(property)]
    fn session_id(&self) -> &str {
        &self.session_id
    }

    #[zbus(property)]
    fn agent_name(&self) -> &str {
        &self.agent_name
    }

    #[zbus(property)]
    fn app_instance_id(&self) -> &str {
        &self.app_instance_id
    }

    #[zbus(property)]
    fn window_id(&self) -> &str {
        &self.window_id
    }

    #[zbus(property)]
    fn is_subagent(&self) -> bool {
        self.is_subagent
    }

    #[zbus(property)]
    fn parent_session_id(&self) -> &str {
        &self.parent_session_id
    }

    #[zbus(property)]
    fn agent_nickname(&self) -> &str {
        &self.agent_nickname
    }

    #[zbus(property)]
    fn agent_role(&self) -> &str {
        &self.agent_role
    }

    #[zbus(property)]
    fn session_title(&self) -> &str {
        &self.session_title
    }

    #[zbus(property)]
    fn state(&self) -> &str {
        self.state.as_str()
    }

    #[zbus(property)]
    fn task_complete(&self) -> bool {
        self.task_complete
    }

    #[zbus(property)]
    fn waiting_task_count(&self) -> u32 {
        self.waiting_task_count
    }

    #[zbus(property)]
    fn requires_attention(&self) -> bool {
        self.requires_attention
    }

    #[zbus(property)]
    fn attention_reasons(&self) -> Vec<&str> {
        self.attention_reasons_value()
    }

    #[zbus(property)]
    fn context_pct(&self) -> f64 {
        self.context_pct
    }

    #[zbus(property)]
    fn model_name(&self) -> &str {
        &self.model_name
    }

    #[zbus(property)]
    fn provider_id(&self) -> &str {
        &self.provider_id
    }

    #[zbus(property)]
    fn reasoning_effort(&self) -> &str {
        &self.reasoning_effort
    }

    #[zbus(property)]
    fn token_usage(&self) -> agent_dbus_core::telemetry::TokenUsage {
        self.token_usage.clone()
    }

    #[zbus(property)]
    fn last_token_usage(&self) -> agent_dbus_core::telemetry::TokenUsage {
        self.last_token_usage.clone()
    }

    #[zbus(property)]
    fn usage_epoch(&self) -> u64 {
        self.usage_epoch
    }

    #[zbus(property)]
    fn usage_revision(&self) -> u64 {
        self.usage_revision
    }

    #[zbus(property)]
    fn cwd(&self) -> &str {
        &self.cwd
    }

    #[zbus(property)]
    fn cost_usd(&self) -> f64 {
        self.cost_usd
    }

    #[zbus(property)]
    fn five_hour_usage_pct(&self) -> f64 {
        self.five_hour_usage_pct
    }

    #[zbus(property)]
    fn five_hour_resets_at(&self) -> u64 {
        self.five_hour_resets_at
    }

    #[zbus(property)]
    fn seven_day_usage_pct(&self) -> f64 {
        self.seven_day_usage_pct
    }

    #[zbus(property)]
    fn seven_day_resets_at(&self) -> u64 {
        self.seven_day_resets_at
    }

    #[zbus(property)]
    fn pending_prompt(&self) -> &str {
        self.pending_prompt_value()
    }

    #[zbus(property)]
    fn pending_detail_kind(&self) -> &str {
        self.pending_detail_kind_value()
    }

    #[zbus(property)]
    fn pending_detail_text(&self) -> &str {
        self.pending_detail_text_value()
    }

    #[zbus(property)]
    fn pending_options(&self) -> Vec<&str> {
        self.pending_options_value()
    }

    #[zbus(property)]
    fn pending_count(&self) -> u32 {
        self.pending_requests.len() as u32
    }

    #[zbus(property)]
    fn pending_request_ids(&self) -> Vec<&str> {
        self.pending_request_ids_value()
    }

    #[zbus(property)]
    fn pending_prompts(&self) -> Vec<&str> {
        self.pending_prompts_value()
    }

    #[zbus(property)]
    fn pending_detail_kinds(&self) -> Vec<&str> {
        self.pending_detail_kinds_value()
    }

    #[zbus(property)]
    fn pending_detail_texts(&self) -> Vec<&str> {
        self.pending_detail_texts_value()
    }

    #[zbus(property)]
    fn pending_options_list(&self) -> Vec<Vec<&str>> {
        self.pending_options_list_value()
    }

    #[zbus(property)]
    fn pending_option_descriptions(&self) -> Vec<&str> {
        self.pending_option_descriptions_value()
    }

    #[zbus(property)]
    fn pending_option_descriptions_list(&self) -> Vec<Vec<&str>> {
        self.pending_option_descriptions_list_value()
    }

    async fn respond_to_elicitation(
        &mut self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        answer: &str,
    ) {
        if !answer.is_empty()
            && let Some(request_id) = self.take_pending_response(None)
        {
            global_request_broker().respond(&request_id, answer.to_string());
            if let Err(err) = self.emit_pending_changed(&emitter).await {
                warn!(%err, "failed to emit pending response properties");
            }
        }
    }

    async fn respond_to_elicitation_by_id(
        &mut self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        request_id: &str,
        answer: &str,
    ) {
        if !request_id.is_empty()
            && !answer.is_empty()
            && let Some(pending_request_id) = self.take_pending_response(Some(request_id))
        {
            global_request_broker().respond(&pending_request_id, answer.to_string());
            if let Err(err) = self.emit_pending_changed(&emitter).await {
                warn!(%err, "failed to emit pending response properties");
            }
        }
    }

    #[zbus(signal)]
    async fn elicitation_requested(
        emitter: &SignalEmitter<'_>,
        prompt: &str,
        options: &[&str],
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn elicitation_requested_with_id(
        emitter: &SignalEmitter<'_>,
        request_id: &str,
        prompt: &str,
        options: &[&str],
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn elicitation_requested_with_details(
        emitter: &SignalEmitter<'_>,
        prompt: &str,
        options: &[&str],
        option_descriptions: &[&str],
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn elicitation_requested_with_id_and_details(
        emitter: &SignalEmitter<'_>,
        request_id: &str,
        prompt: &str,
        options: &[&str],
        option_descriptions: &[&str],
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn notification(emitter: &SignalEmitter<'_>, message: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn token_usage_reported(
        emitter: &SignalEmitter<'_>,
        report: &agent_dbus_core::telemetry::UsageReport,
    ) -> zbus::Result<()>;
}

pub async fn emit_notification(emitter: &SignalEmitter<'_>, message: &str) -> zbus::Result<()> {
    SessionObject::notification(emitter, message).await
}

pub async fn emit_elicitation(
    emitter: &SignalEmitter<'_>,
    prompt: &str,
    options: &[&str],
) -> zbus::Result<()> {
    SessionObject::elicitation_requested(emitter, prompt, options).await
}

pub async fn emit_elicitation_with_id(
    emitter: &SignalEmitter<'_>,
    request_id: &str,
    prompt: &str,
    options: &[&str],
) -> zbus::Result<()> {
    SessionObject::elicitation_requested_with_id(emitter, request_id, prompt, options).await
}

pub async fn emit_elicitation_with_details(
    emitter: &SignalEmitter<'_>,
    prompt: &str,
    options: &[&str],
    option_descriptions: &[&str],
) -> zbus::Result<()> {
    SessionObject::elicitation_requested_with_details(emitter, prompt, options, option_descriptions)
        .await
}

pub async fn emit_elicitation_with_id_and_details(
    emitter: &SignalEmitter<'_>,
    request_id: &str,
    prompt: &str,
    options: &[&str],
    option_descriptions: &[&str],
) -> zbus::Result<()> {
    SessionObject::elicitation_requested_with_id_and_details(
        emitter,
        request_id,
        prompt,
        options,
        option_descriptions,
    )
    .await
}

pub async fn update_session(
    conn: &zbus::Connection,
    agent_name: &str,
    session_id: &str,
    f: impl FnOnce(&mut SessionObject),
) -> zbus::Result<()> {
    let path = session_path(agent_name, session_id);

    // Apply the update to the object *before* publishing it, so the
    // ObjectManager `InterfacesAdded` payload carries real metadata. Publishing
    // first and then emitting `PropertiesChanged` announces the session with
    // `WindowId ""`, `State "no-session"` and `Cwd ""`; consumers that snapshot
    // properties out of `InterfacesAdded` instead of following
    // `PropertiesChanged` then cache those empty values forever and can never
    // match the session to its window.
    {
        let _create_guard = session_create_lock().lock().await;
        if !session_exists(conn, &path).await {
            let mut session = SessionObject::new(agent_name, session_id);
            f(&mut session);
            let created = conn
                .object_server()
                .at(&path, session)
                .await
                .map_err(|err| {
                    warn!(%err, %session_id, "failed to create session object");
                    err
                })?;
            if created {
                debug!(session_id = %session_id, "created session object with initial state");
                return Ok(());
            }
            // Unreachable while every creator takes `session_create_lock`. Fall
            // through rather than silently dropping the update if that changes.
            warn!(%session_id, "session object appeared while creating it");
            return Ok(());
        }
    }

    let iface_ref = conn
        .object_server()
        .interface::<_, SessionObject>(&path)
        .await?;
    let (before, after) = {
        let mut iface = iface_ref.get_mut().await;
        let before = iface.snapshot();
        iface.agent_name = agent_name.to_string();
        iface.session_id = session_id.to_string();
        f(&mut iface);
        let after = iface.snapshot();
        (before, after)
    };
    let emitter = iface_ref.signal_emitter();
    let iface = iface_ref.get().await;
    debug!(
        session_id = %session_id,
        state = %iface.state.as_str(),
        task_complete = %iface.task_complete,
        requires_attention = %iface.requires_attention,
        context_pct = %iface.context_pct,
        model = %iface.model_name,
        "session updated"
    );
    emit_changed_properties(&iface, emitter, &before, &after).await?;
    Ok(())
}

pub async fn update_existing_session(
    conn: &zbus::Connection,
    agent_name: &str,
    session_id: &str,
    f: impl FnOnce(&mut SessionObject),
) -> zbus::Result<()> {
    let path = session_path(agent_name, session_id);
    let Ok(iface_ref) = conn
        .object_server()
        .interface::<_, SessionObject>(&path)
        .await
    else {
        return Ok(());
    };
    let (before, after) = {
        let mut iface = iface_ref.get_mut().await;
        let before = iface.snapshot();
        iface.agent_name = agent_name.to_string();
        iface.session_id = session_id.to_string();
        f(&mut iface);
        let after = iface.snapshot();
        (before, after)
    };
    let emitter = iface_ref.signal_emitter();
    let iface = iface_ref.get().await;
    emit_changed_properties(&iface, emitter, &before, &after).await?;
    Ok(())
}

#[cfg(test)]
mod supersession_tests {
    use super::*;

    fn origin(agent: &str, session: &str, app: &str, window: &str) -> SessionOrigin {
        SessionOrigin {
            agent_name: agent.to_owned(),
            session_id: session.to_owned(),
            app_instance_id: app.to_owned(),
            window_id: window.to_owned(),
            is_subagent: false,
        }
    }

    #[test]
    fn supersedes_previous_session_on_the_same_window() {
        let origins = vec![
            origin("codex", "old", "app-1", "window-1"),
            origin("codex", "other-window", "app-2", "window-2"),
        ];

        assert_eq!(
            superseded_origins(&origins, "codex", "new", Some("app-1"), Some("window-1")),
            vec![("codex".to_owned(), "old".to_owned())]
        );
    }

    #[test]
    fn supersedes_across_agents_sharing_a_terminal() {
        let origins = vec![origin("claude", "old", "app-1", "window-1")];

        assert_eq!(
            superseded_origins(&origins, "codex", "new", Some("app-1"), Some("window-1")),
            vec![("claude".to_owned(), "old".to_owned())]
        );
    }

    #[test]
    fn never_supersedes_subagents() {
        let mut subagent = origin("codex", "child", "app-1", "window-1");
        subagent.is_subagent = true;

        assert!(
            superseded_origins(&[subagent], "codex", "new", Some("app-1"), Some("window-1"))
                .is_empty()
        );
    }

    #[test]
    fn no_transport_metadata_supersedes_nothing() {
        let origins = vec![origin("codex", "old", "app-1", "window-1")];

        assert!(superseded_origins(&origins, "codex", "new", None, None).is_empty());
    }

    #[test]
    fn does_not_supersede_when_the_current_session_is_the_only_match() {
        let origins = vec![origin("codex", "current", "app-1", "window-1")];

        assert!(
            superseded_origins(
                &origins,
                "codex",
                "current",
                Some("app-1"),
                Some("window-1")
            )
            .is_empty()
        );
    }
}
