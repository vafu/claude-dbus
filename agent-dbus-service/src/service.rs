use std::sync::atomic::{AtomicU64, Ordering};

use tokio::io::AsyncWriteExt;
use tokio::time::{Duration, timeout};
use tracing::{debug, info, warn};

use crate::dbus::{PendingRequest, SessionObject};
use crate::locus::LinkedSessions;
use crate::providers::codex::subagent::{SubagentInfo, codex_subagent_info};
use crate::providers::codex::title::codex_thread_title;
use crate::providers::gemini::is_gemini_agent;
use crate::request_broker::global_request_broker;
use crate::session_parents::maybe_watch_parent;
use crate::session_store::{
    emit_elicitation, emit_elicitation_with_details, emit_elicitation_with_id,
    emit_elicitation_with_id_and_details, emit_notification, log_zbus_result, remove_session,
    subagent_parent_session_id, update_session,
};
use crate::socket::read_raw_hook;
use crate::types::SessionState;
use crate::{EndedSessions, SessionParents};
use agent_dbus_core::constants::APPROVAL_UI_BUS_NAME;
use agent_dbus_core::path::{session_key, session_path};

mod metrics;
mod permission;

#[cfg(test)]
use crate::providers::codex::compact::{CodexCompactLogEvent, parse_codex_compact_log_line};
#[cfg(test)]
use crate::providers::codex::metrics::codex_context_pct;
#[cfg(test)]
use crate::providers::codex::subagent::subagent_info_from_value;
#[cfg(test)]
use crate::providers::codex::title::parse_codex_session_index_line;
#[cfg(test)]
use crate::providers::codex::title::parse_codex_thread_title_json;
use metrics::{apply_usage_limits, context_pct};
use permission::{
    build_elicitation_options, build_permission_detail, build_permission_option_descriptions,
    build_permission_options, build_permission_prompt, permission_response,
    should_defer_codex_permission_to_auto_review,
};

static NEXT_PENDING_REQUEST_ID: AtomicU64 = AtomicU64::new(1);
const DEFAULT_ELICITATION_TIMEOUT: Duration = Duration::from_secs(10 * 60);

struct ElicitationRequest {
    /// Empty for requests that do not gate a specific tool.
    tool_name: String,
    prompt: String,
    detail_kind: String,
    detail_text: String,
    options: Vec<String>,
    option_descriptions: Vec<String>,
}

pub async fn handle_hook_connection(
    mut stream: tokio::net::UnixStream,
    conn: zbus::Connection,
    ended: EndedSessions,
    session_parents: SessionParents,
    linked_sessions: LinkedSessions,
) {
    let Some(hook) = read_raw_hook(&mut stream).await else {
        return;
    };
    let data = &hook.data;
    let event = hook.event.clone();
    let agent_name = hook.agent.clone();
    let session_id = hook.session_id.clone();
    // Ended sessions must not be recreated by late hooks. `/clear` leaves the
    // previous session's hooks running in the same terminal, so stale tool
    // traffic would otherwise resurrect it and re-claim the window relation.
    // `codex resume` intentionally reuses a session id; its SessionStart
    // carries source=resume and reopens the session.
    let session_key_value = session_key(&agent_name, &session_id);
    if ended.lock().await.contains(&session_key_value) {
        let resumes = event == "SessionStart" && data["source"].as_str() == Some("resume");
        if !resumes {
            info!(agent = %agent_name, event = %event, session_id = %session_id, "skipping hook for ended session");
            return;
        }
        ended.lock().await.remove(&session_key_value);
    }
    // Subagent sessions never own a window or app instance: they run inside
    // their parent's context, and claiming transport metadata would shadow
    // the parent's tile and locus relations (first match wins downstream).
    // The stored lookup covers later hook events whose payload carries no
    // lineage of its own.
    let hook_subagent = hook_subagent_info(&agent_name, &session_id, data);
    let stored_subagent = if hook_subagent.is_none() {
        subagent_parent_session_id(&conn, &agent_name, &session_id).await
    } else {
        None
    };
    let (app_instance_id, window_id) = transport_metadata_for_hook(
        hook_subagent.is_some() || stored_subagent.is_some(),
        hook.app_instance_id.clone(),
        hook.window_id.clone(),
    );
    let codex_home = hook.codex_home.clone();
    // Mark subagent identity on any event carrying lineage, not just the
    // branches below: hook bursts routinely interleave, and the creating
    // event is not guaranteed to be the one holding the lineage.
    ensure_subagent_identity(&conn, &agent_name, &session_id, hook_subagent.as_ref()).await;
    info!(agent = %agent_name, event = %event, session_id = %session_id, "hook received");
    tracing::debug!(data = %data, "hook data");

    refresh_session_title(
        &conn,
        &agent_name,
        &session_id,
        app_instance_id.as_deref(),
        window_id.as_deref(),
        data,
    )
    .await;

    maybe_watch_parent(&session_parents, &agent_name, &session_id, hook.parent_pid).await;

    match event.as_str() {
        "Telemetry"
            if agent_dbus_core::agent::is_opencode_agent(&agent_name)
                || agent_dbus_core::agent::is_pi_agent(&agent_name) =>
        {
            let mut report = None;
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_transport_metadata(
                        d,
                        &session_id,
                        app_instance_id.as_deref(),
                        window_id.as_deref(),
                    );
                    apply_provider_metadata(
                        d,
                        &agent_name,
                        &session_id,
                        codex_home.as_deref(),
                        data,
                    );
                    if let Some(cwd) = data["cwd"].as_str().filter(|cwd| !cwd.is_empty()) {
                        d.cwd = cwd.to_owned();
                    }
                    report = crate::providers::telemetry::apply_telemetry(d, data);
                })
                .await,
                "provider telemetry",
                &session_id,
            );
            if let Some(report) = report {
                let path = session_path(&agent_name, &session_id);
                if let Ok(iface) = conn
                    .object_server()
                    .interface::<_, SessionObject>(&path)
                    .await
                {
                    log_zbus_result(
                        SessionObject::token_usage_reported(iface.signal_emitter(), &report).await,
                        "emit provider usage",
                        &session_id,
                    );
                }
            }
        }
        "UpdateState" => {
            if ended
                .lock()
                .await
                .remove(&session_key(&agent_name, &session_id))
            {
                info!(session_id = %session_id, "skipping UpdateState for ended session");
                return;
            }
            let model = data["model"]["display_name"]
                .as_str()
                .or_else(|| data["model"].as_str())
                .unwrap_or("unknown")
                .to_string();
            let cwd = data["cwd"].as_str().unwrap_or("").to_string();
            let cost_usd = data["cost"]["total_cost_usd"].as_f64().unwrap_or(0.0);
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_transport_metadata(
                        d,
                        &session_id,
                        app_instance_id.as_deref(),
                        window_id.as_deref(),
                    );
                    apply_provider_metadata(
                        d,
                        &agent_name,
                        &session_id,
                        codex_home.as_deref(),
                        data,
                    );
                    if let Some(ctx_pct) = context_pct(data) {
                        d.context_pct = ctx_pct;
                    }
                    d.model_name = model.clone();
                    d.cwd = cwd.clone();
                    d.cost_usd = cost_usd;
                    apply_usage_limits(d, &agent_name, &session_id, data);
                    apply_update_state(d, data);
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "SessionStart" => {
            supersede_stale_sessions(
                &conn,
                &ended,
                &session_parents,
                &linked_sessions,
                &agent_name,
                &session_id,
                app_instance_id.as_deref(),
                window_id.as_deref(),
            )
            .await;
            let model = model_name(data);
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_transport_metadata(
                        d,
                        &session_id,
                        app_instance_id.as_deref(),
                        window_id.as_deref(),
                    );
                    apply_provider_metadata(
                        d,
                        &agent_name,
                        &session_id,
                        codex_home.as_deref(),
                        data,
                    );
                    d.model_name = model.clone();
                    d.cwd = data["cwd"].as_str().unwrap_or("").to_string();
                    apply_usage_limits(d, &agent_name, &session_id, data);
                    begin_turn(d, SessionState::Idle);
                    clear_pending_and_attention(d);
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "Stop" | "AfterAgent" => {
            // Same duplicate protection as SessionStart: the first Stop
            // already removed subagent sessions and settled top-level ones,
            // so a second delivery must not recreate or re-mark anything.
            let subagent_info = hook_subagent.as_ref().cloned();
            let parent_session_id = if let Some(info) = subagent_info.as_ref() {
                Some(info.parent_session_id.clone())
            } else {
                subagent_parent_session_id(&conn, &agent_name, &session_id).await
            };
            if parent_session_id.is_some() {
                remove_session(
                    &conn,
                    &ended,
                    &session_parents,
                    &linked_sessions,
                    &agent_name,
                    &session_id,
                )
                .await;
                info!(agent = %agent_name, session_id = %session_id, "removed subagent session after Stop");
                return;
            }
            let model = model_name(data);
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_transport_metadata(
                        d,
                        &session_id,
                        app_instance_id.as_deref(),
                        window_id.as_deref(),
                    );
                    apply_provider_metadata(
                        d,
                        &agent_name,
                        &session_id,
                        codex_home.as_deref(),
                        data,
                    );
                    mark_turn_complete(d);
                    if hook_state(data) == Some(SessionState::Waiting) {
                        d.state = SessionState::Waiting;
                        d.waiting_task_count = hook_waiting_task_count(data).unwrap_or(0);
                    }
                    clear_pending_and_attention(d);
                    d.model_name = model.clone();
                    d.cwd = data["cwd"].as_str().unwrap_or("").to_string();
                    apply_usage_limits(d, &agent_name, &session_id, data);
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "SessionEnd" => {
            remove_session(
                &conn,
                &ended,
                &session_parents,
                &linked_sessions,
                &agent_name,
                &session_id,
            )
            .await;
        }

        "Interrupt" => {
            // A cancelled turn does not emit Stop, so without this the session
            // stays thinking/tool-use until the next prompt.
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_transport_metadata(
                        d,
                        &session_id,
                        app_instance_id.as_deref(),
                        window_id.as_deref(),
                    );
                    apply_provider_metadata(
                        d,
                        &agent_name,
                        &session_id,
                        codex_home.as_deref(),
                        data,
                    );
                    mark_turn_complete(d);
                    clear_pending_and_attention(d);
                    d.model_name = model_name(data);
                    d.cwd = data["cwd"].as_str().unwrap_or("").to_string();
                    apply_usage_limits(d, &agent_name, &session_id, data);
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "TaskCompleted" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_transport_metadata(
                        d,
                        &session_id,
                        app_instance_id.as_deref(),
                        window_id.as_deref(),
                    );
                    apply_provider_metadata(
                        d,
                        &agent_name,
                        &session_id,
                        codex_home.as_deref(),
                        data,
                    );
                    mark_turn_complete(d);
                    clear_pending_and_attention(d);
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "UserPromptSubmit" | "BeforeAgent" | "BeforeModel" | "BeforeToolSelection" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_transport_metadata(
                        d,
                        &session_id,
                        app_instance_id.as_deref(),
                        window_id.as_deref(),
                    );
                    apply_provider_metadata(
                        d,
                        &agent_name,
                        &session_id,
                        codex_home.as_deref(),
                        data,
                    );
                    begin_turn(d, SessionState::Thinking);
                    clear_pending_and_attention(d);
                    d.model_name = model_name(data);
                    d.cwd = data["cwd"].as_str().unwrap_or("").to_string();
                    apply_usage_limits(d, &agent_name, &session_id, data);
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "AfterModel" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_transport_metadata(
                        d,
                        &session_id,
                        app_instance_id.as_deref(),
                        window_id.as_deref(),
                    );
                    apply_provider_metadata(
                        d,
                        &agent_name,
                        &session_id,
                        codex_home.as_deref(),
                        data,
                    );
                    set_in_turn_state(d, SessionState::Thinking);
                    d.model_name = model_name(data);
                    d.cwd = data["cwd"].as_str().unwrap_or("").to_string();
                    apply_usage_limits(d, &agent_name, &session_id, data);
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "BeforeTool" if is_gemini_agent(&agent_name) => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_transport_metadata(
                        d,
                        &session_id,
                        app_instance_id.as_deref(),
                        window_id.as_deref(),
                    );
                    apply_provider_metadata(
                        d,
                        &agent_name,
                        &session_id,
                        codex_home.as_deref(),
                        data,
                    );
                    set_in_turn_state(d, SessionState::ToolUse);
                    d.model_name = model_name(data);
                    d.cwd = data["cwd"].as_str().unwrap_or("").to_string();
                    apply_usage_limits(d, &agent_name, &session_id, data);
                })
                .await,
                "update_session",
                &session_id,
            );
            let options = build_permission_options(data);
            let option_descriptions = build_permission_option_descriptions(data, &options);
            let detail = build_permission_detail(data);
            let response = handle_elicitation_event(
                &conn,
                &agent_name,
                &session_id,
                app_instance_id.as_deref(),
                window_id.as_deref(),
                ElicitationRequest {
                    tool_name: hook_tool_name(data),
                    prompt: build_permission_prompt(data),
                    detail_kind: detail.kind,
                    detail_text: detail.text,
                    options,
                    option_descriptions,
                },
            )
            .await;
            if let Some(decision) = permission_response(&agent_name, data, &response) {
                if let Err(err) = stream.write_all(decision.as_bytes()).await {
                    warn!(%err, "failed to write gemini tool response");
                }
            } else {
                info!(agent = %agent_name, session_id = %session_id, "gemini tool request ended without an explicit response");
            }
        }

        "PreToolUse" | "BeforeTool" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_transport_metadata(
                        d,
                        &session_id,
                        app_instance_id.as_deref(),
                        window_id.as_deref(),
                    );
                    apply_provider_metadata(
                        d,
                        &agent_name,
                        &session_id,
                        codex_home.as_deref(),
                        data,
                    );
                    set_in_turn_state(d, SessionState::ToolUse);
                    if is_user_input_tool(data) {
                        d.set_attention_reason("request-user-input");
                    }
                    d.model_name = model_name(data);
                    d.cwd = data["cwd"].as_str().unwrap_or("").to_string();
                    apply_usage_limits(d, &agent_name, &session_id, data);
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "PostToolUse" | "AfterTool" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_transport_metadata(
                        d,
                        &session_id,
                        app_instance_id.as_deref(),
                        window_id.as_deref(),
                    );
                    apply_provider_metadata(
                        d,
                        &agent_name,
                        &session_id,
                        codex_home.as_deref(),
                        data,
                    );
                    set_in_turn_state(d, SessionState::Thinking);
                    clear_transient_attention(d);
                    // The tool ran, so its approval prompt has been answered —
                    // possibly in the agent's own UI, which leaves our request
                    // orphaned. Scoped to this tool because other tools may
                    // still be waiting on prompts of their own.
                    let cancelled = d.cancel_pending_requests_for_tool(&hook_tool_name(data));
                    if cancelled > 0 {
                        debug!(
                            %session_id,
                            cancelled,
                            tool = %hook_tool_name(data),
                            "cancelled approval requests for a tool that already ran"
                        );
                    }
                    d.model_name = model_name(data);
                    d.cwd = data["cwd"].as_str().unwrap_or("").to_string();
                    apply_usage_limits(d, &agent_name, &session_id, data);
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "Notify" | "Notification" => {
            let message = data["message"].as_str().unwrap_or("").to_string();
            let path = session_path(&agent_name, &session_id);
            if let Ok(iface_ref) = conn
                .object_server()
                .interface::<_, SessionObject>(&path)
                .await
            {
                let emitter = iface_ref.signal_emitter();
                log_zbus_result(
                    emit_notification(emitter, &message).await,
                    "emit_notification",
                    &session_id,
                );
            }
        }

        "PreCompact" | "PreCompress" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_transport_metadata(
                        d,
                        &session_id,
                        app_instance_id.as_deref(),
                        window_id.as_deref(),
                    );
                    apply_provider_metadata(
                        d,
                        &agent_name,
                        &session_id,
                        codex_home.as_deref(),
                        data,
                    );
                    set_in_turn_state(d, SessionState::Compacting);
                    clear_pending_and_attention(d);
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "PostCompact" | "PostCompress" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_transport_metadata(
                        d,
                        &session_id,
                        app_instance_id.as_deref(),
                        window_id.as_deref(),
                    );
                    apply_provider_metadata(
                        d,
                        &agent_name,
                        &session_id,
                        codex_home.as_deref(),
                        data,
                    );
                    if d.state == SessionState::Compacting && !d.task_complete {
                        // PostCompact fires inside the turn; the agent resumes
                        // working unless a later Stop/Interrupt ends it.
                        set_in_turn_state(d, SessionState::Thinking);
                    }
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "PermissionRequest" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_transport_metadata(
                        d,
                        &session_id,
                        app_instance_id.as_deref(),
                        window_id.as_deref(),
                    );
                    apply_provider_metadata(
                        d,
                        &agent_name,
                        &session_id,
                        codex_home.as_deref(),
                        data,
                    );
                    d.model_name = model_name(data);
                    d.cwd = data["cwd"].as_str().unwrap_or("").to_string();
                    apply_usage_limits(d, &agent_name, &session_id, data);
                })
                .await,
                "update_session",
                &session_id,
            );
            if should_defer_codex_permission_to_auto_review(&agent_name, data) {
                sync_transport_link(
                    &agent_name,
                    &session_id,
                    app_instance_id.as_deref(),
                    window_id.as_deref(),
                    &linked_sessions,
                )
                .await;
                info!(agent = %agent_name, session_id = %session_id, "deferred codex permission request to auto-review");
                return;
            }
            if !approval_ui_attached(&conn).await {
                // Nothing on the bus can answer a blocking request right now.
                // Returning without a decision makes Codex (and Claude) fall
                // back to their own native approval prompt instead of sitting
                // in "running hook" until the elicitation times out.
                sync_transport_link(
                    &agent_name,
                    &session_id,
                    app_instance_id.as_deref(),
                    window_id.as_deref(),
                    &linked_sessions,
                )
                .await;
                info!(
                    agent = %agent_name,
                    session_id = %session_id,
                    "no approval UI attached; leaving permission prompt to the agent"
                );
                return;
            }
            let options = build_permission_options(data);
            let option_descriptions = build_permission_option_descriptions(data, &options);
            let detail = build_permission_detail(data);
            let response = handle_elicitation_event(
                &conn,
                &agent_name,
                &session_id,
                app_instance_id.as_deref(),
                window_id.as_deref(),
                ElicitationRequest {
                    tool_name: hook_tool_name(data),
                    prompt: build_permission_prompt(data),
                    detail_kind: detail.kind,
                    detail_text: detail.text,
                    options,
                    option_descriptions,
                },
            )
            .await;
            if let Some(decision) = permission_response(&agent_name, data, &response) {
                if let Err(err) = stream.write_all(decision.as_bytes()).await {
                    warn!(%err, "failed to write permission response");
                }
            } else {
                info!(agent = %agent_name, session_id = %session_id, "permission request ended without an explicit response");
            }
        }

        "Elicitation" => {
            let prompt = data["elicitation"]["message"]
                .as_str()
                .or_else(|| data["message"].as_str())
                .unwrap_or("Agent needs input")
                .to_string();
            let options = build_elicitation_options(data);
            let option_descriptions = vec![String::new(); options.len()];
            let response = handle_elicitation_event(
                &conn,
                &agent_name,
                &session_id,
                app_instance_id.as_deref(),
                window_id.as_deref(),
                ElicitationRequest {
                    tool_name: String::new(),
                    prompt,
                    detail_kind: String::new(),
                    detail_text: String::new(),
                    options,
                    option_descriptions,
                },
            )
            .await;
            if let Err(err) = stream.write_all(response.as_bytes()).await {
                warn!(%err, "failed to write elicitation response");
            }
        }

        "RequestUserInput" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_nonblocking_attention(
                        d,
                        &agent_name,
                        &session_id,
                        data,
                        "request-user-input",
                        SessionState::Thinking,
                        false,
                    );
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "RequestUserInputResolved" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    d.clear_attention_reason("request-user-input");
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "PlanModePrompt" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_nonblocking_attention(
                        d,
                        &agent_name,
                        &session_id,
                        data,
                        "plan-mode-prompt",
                        SessionState::Idle,
                        true,
                    );
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "PlanModePromptResolved" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    d.clear_attention_reason("plan-mode-prompt");
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "AgentTurnCompleteAttention" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_nonblocking_attention(
                        d,
                        &agent_name,
                        &session_id,
                        data,
                        "agent-turn-complete",
                        SessionState::Idle,
                        true,
                    );
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "AgentTurnCompleteAttentionResolved" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    d.clear_attention_reason("agent-turn-complete");
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "ToolSuggestion" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_nonblocking_attention(
                        d,
                        &agent_name,
                        &session_id,
                        data,
                        "tool-suggestion",
                        SessionState::Idle,
                        false,
                    );
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "ToolSuggestionResolved" => {
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    d.clear_attention_reason("tool-suggestion");
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "ExecApprovalRequest" => {
            apply_attention_event(
                &conn,
                &agent_name,
                &session_id,
                data,
                "exec-approval",
                SessionState::Thinking,
                false,
            )
            .await;
        }

        "ExecApprovalResolved" => {
            clear_attention_event(&conn, &agent_name, &session_id, "exec-approval").await;
        }

        "ApplyPatchApprovalRequest" => {
            apply_attention_event(
                &conn,
                &agent_name,
                &session_id,
                data,
                "apply-patch-approval",
                SessionState::Thinking,
                false,
            )
            .await;
        }

        "ApplyPatchApprovalResolved" => {
            clear_attention_event(&conn, &agent_name, &session_id, "apply-patch-approval").await;
        }

        "RequestPermissions" => {
            apply_attention_event(
                &conn,
                &agent_name,
                &session_id,
                data,
                "request-permissions",
                SessionState::Thinking,
                false,
            )
            .await;
        }

        "RequestPermissionsResolved" => {
            clear_attention_event(&conn, &agent_name, &session_id, "request-permissions").await;
        }

        "McpServerElicitationRequest" => {
            apply_attention_event(
                &conn,
                &agent_name,
                &session_id,
                data,
                "mcp-server-elicitation",
                SessionState::Thinking,
                false,
            )
            .await;
        }

        "McpServerElicitationResolved" => {
            clear_attention_event(&conn, &agent_name, &session_id, "mcp-server-elicitation").await;
        }

        "AttentionRequired" => {
            let reason = attention_reason(data);
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    apply_nonblocking_attention(
                        d,
                        &agent_name,
                        &session_id,
                        data,
                        &reason,
                        attention_state(data).unwrap_or(SessionState::Idle),
                        data["task_complete"].as_bool().unwrap_or(d.task_complete),
                    );
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        "AttentionResolved" => {
            let reason = attention_reason(data);
            log_zbus_result(
                update_session(&conn, &agent_name, &session_id, |d| {
                    d.clear_attention_reason(&reason);
                })
                .await,
                "update_session",
                &session_id,
            );
        }

        other => {
            info!("Unknown hook event: {}", other);
        }
    }

    if event != "SessionEnd" {
        sync_transport_link(
            &agent_name,
            &session_id,
            app_instance_id.as_deref(),
            window_id.as_deref(),
            &linked_sessions,
        )
        .await;
    }
}

async fn sync_transport_link(
    agent_name: &str,
    session_id: &str,
    app_instance_id: Option<&str>,
    window_id: Option<&str>,
    linked_sessions: &LinkedSessions,
) {
    crate::locus::sync_session_link(
        agent_name,
        session_id,
        app_instance_id,
        window_id,
        linked_sessions,
    )
    .await;
}

async fn apply_attention_event(
    conn: &zbus::Connection,
    agent_name: &str,
    session_id: &str,
    data: &serde_json::Value,
    reason: &str,
    state: SessionState,
    task_complete: bool,
) {
    log_zbus_result(
        update_session(conn, agent_name, session_id, |d| {
            apply_nonblocking_attention(
                d,
                agent_name,
                session_id,
                data,
                reason,
                state,
                task_complete,
            );
        })
        .await,
        "update_session",
        session_id,
    );
}

/// Removes sessions replaced by a new one on the same transport.
///
/// `/clear` opens a fresh session in the same terminal without ending the old
/// one. Keeping both live makes the old object keep reclaiming the window and
/// app-instance relations whenever late hooks arrive.
async fn supersede_stale_sessions(
    conn: &zbus::Connection,
    ended: &EndedSessions,
    session_parents: &SessionParents,
    linked_sessions: &LinkedSessions,
    agent_name: &str,
    session_id: &str,
    app_instance_id: Option<&str>,
    window_id: Option<&str>,
) {
    let replaced =
        crate::dbus::superseded_sessions(conn, agent_name, session_id, app_instance_id, window_id)
            .await;
    for (old_agent, old_session) in replaced {
        info!(
            agent = %old_agent,
            session_id = %old_session,
            replaced_by = %session_id,
            "superseding stale session on the same window"
        );
        remove_session(
            conn,
            ended,
            session_parents,
            linked_sessions,
            &old_agent,
            &old_session,
        )
        .await;
    }
}

async fn clear_attention_event(
    conn: &zbus::Connection,
    agent_name: &str,
    session_id: &str,
    reason: &str,
) {
    log_zbus_result(
        update_session(conn, agent_name, session_id, |d| {
            d.clear_attention_reason(reason);
        })
        .await,
        "update_session",
        session_id,
    );
}

async fn refresh_session_title(
    conn: &zbus::Connection,
    agent_name: &str,
    session_id: &str,
    app_instance_id: Option<&str>,
    window_id: Option<&str>,
    data: &serde_json::Value,
) {
    let Some(title) = session_title(agent_name, session_id, data) else {
        return;
    };
    if title.is_empty() {
        return;
    }
    log_zbus_result(
        update_session(conn, agent_name, session_id, |d| {
            // This runs ahead of the per-event handlers, so it can be what first
            // publishes the session. Seed the transport metadata too, otherwise
            // the session would be announced with an empty `WindowId`.
            apply_transport_metadata(d, session_id, app_instance_id, window_id);
            d.session_title = title;
        })
        .await,
        "update_session",
        session_id,
    );
}

fn session_title(agent_name: &str, session_id: &str, data: &serde_json::Value) -> Option<String> {
    hook_session_title(data).or_else(|| {
        (agent_name == "codex")
            .then(|| codex_thread_title(session_id))
            .flatten()
    })
}

fn hook_session_title(data: &serde_json::Value) -> Option<String> {
    let paths: &[&[&str]] = &[
        &["session_title"],
        &["thread_name"],
        &["title"],
        &["payload", "session_title"],
        &["payload", "thread_name"],
        &["payload", "title"],
    ];
    json_string_at_any(data, paths).filter(|title| !title.is_empty())
}

fn model_name(data: &serde_json::Value) -> String {
    data["model"]["display_name"]
        .as_str()
        .or_else(|| data["model"].as_str())
        .or_else(|| data["llm_request"]["model"].as_str())
        .unwrap_or("unknown")
        .to_string()
}

/// Resolves subagent metadata for any agent with a known encoding.
///
/// Codex embeds subagent lineage in its hook payloads; OpenCode tracks
/// subagents as child sessions with a parent id. Returns `None` for
/// top-level sessions.
fn hook_subagent_info(
    agent_name: &str,
    session_id: &str,
    data: &serde_json::Value,
) -> Option<SubagentInfo> {
    codex_subagent_info(agent_name, session_id, data)
        .or_else(|| crate::providers::opencode::opencode_subagent_info(session_id, data))
}

/// Drops window/app-instance linkage for subagent sessions.
///
/// Subagents run inside their parent's context: letting them claim the
/// terminal's transport metadata would shadow the parent session wherever
/// the first match wins (window tiles, locus relations). The session id
/// itself is always kept; only the linkage is dropped.
fn transport_metadata_for_hook(
    is_subagent: bool,
    app_instance_id: Option<String>,
    window_id: Option<String>,
) -> (Option<String>, Option<String>) {
    match is_subagent {
        true => (None, None),
        false => (app_instance_id, window_id),
    }
}
fn apply_subagent_info(session: &mut SessionObject, info: Option<&SubagentInfo>) {
    let Some(info) = info else {
        return;
    };
    session.is_subagent = true;
    session.parent_session_id = info.parent_session_id.clone();
    session.agent_nickname = info.nickname.clone();
    session.agent_role = info.role.clone();
}

/// Records subagent identity outside any single event branch.
///
/// Hook events for one session routinely arrive as a burst (start, state,
/// prompt, tool use within the same millisecond), and lineage may ride on
/// any of them. Centralizing the marking here keeps it independent of
/// branch handling and event order. No-op for top-level sessions.
async fn ensure_subagent_identity(
    conn: &zbus::Connection,
    agent_name: &str,
    session_id: &str,
    info: Option<&SubagentInfo>,
) {
    let Some(info) = info else {
        return;
    };
    log_zbus_result(
        update_session(conn, agent_name, session_id, |d| {
            apply_subagent_info(d, Some(info));
        })
        .await,
        "update_session",
        session_id,
    );
}

fn apply_transport_metadata(
    session: &mut SessionObject,
    session_id: &str,
    app_instance_id: Option<&str>,
    window_id: Option<&str>,
) {
    session.session_id = session_id.to_string();
    if let Some(app_instance_id) = app_instance_id {
        session.app_instance_id = app_instance_id.to_string();
    }
    if let Some(window_id) = window_id {
        session.window_id = window_id.to_string();
    }
}

fn apply_provider_metadata(
    session: &mut SessionObject,
    agent_name: &str,
    session_id: &str,
    codex_home: Option<&str>,
    data: &serde_json::Value,
) {
    if let Some(provider_id) = provider_id(data) {
        session.provider_id = agent_dbus_core::agent::is_codex_agent(agent_name)
            .then(|| {
                crate::providers::codex::provider::provider_id_for_hook(
                    &provider_id,
                    codex_home,
                    session_id,
                )
            })
            .flatten()
            .unwrap_or(provider_id);
    }
}

fn provider_id(data: &serde_json::Value) -> Option<String> {
    const PATHS: &[&[&str]] = &[
        &["provider_id"],
        &["providerID"],
        &["model_provider_id"],
        &["model_provider"],
        &["model", "providerID"],
        &["model", "provider_id"],
        &["payload", "thread_settings", "model_provider_id"],
        &["thread_settings", "model_provider_id"],
        &["info", "model", "providerID"],
        &["llm_request", "model_provider"],
    ];
    json_string_at_any(data, PATHS).filter(|value| !value.trim().is_empty())
}

fn json_string_at(value: &serde_json::Value, path: &[&str]) -> Option<String> {
    let mut current = value;
    for segment in path {
        current = current.get(*segment)?;
    }
    current.as_str().map(str::to_string)
}

fn json_string_at_any(value: &serde_json::Value, paths: &[&[&str]]) -> Option<String> {
    paths.iter().find_map(|path| json_string_at(value, path))
}

fn json_bool_at(value: &serde_json::Value, path: &[&str]) -> Option<bool> {
    let mut current = value;
    for segment in path {
        current = current.get(*segment)?;
    }
    current.as_bool()
}

fn json_bool_at_any(value: &serde_json::Value, paths: &[&[&str]]) -> Option<bool> {
    paths.iter().find_map(|path| json_bool_at(value, path))
}

fn hook_state(data: &serde_json::Value) -> Option<SessionState> {
    let paths: &[&[&str]] = &[
        &["state"],
        &["status"],
        &["session", "state"],
        &["session", "status"],
        &["payload", "state"],
        &["payload", "status"],
    ];
    json_string_at_any(data, paths).and_then(|state| parse_session_state(&state))
}

fn hook_task_complete(data: &serde_json::Value) -> Option<bool> {
    let paths: &[&[&str]] = &[
        &["task_complete"],
        &["taskComplete"],
        &["session", "task_complete"],
        &["session", "taskComplete"],
        &["payload", "task_complete"],
        &["payload", "taskComplete"],
    ];
    json_bool_at_any(data, paths)
}

fn hook_waiting_task_count(data: &serde_json::Value) -> Option<u32> {
    let paths: &[&[&str]] = &[
        &["waiting_task_count"],
        &["waitingTaskCount"],
        &["payload", "waiting_task_count"],
        &["payload", "waitingTaskCount"],
    ];
    for path in paths {
        let mut cursor = data;
        let mut found = true;
        for key in *path {
            if let Some(next) = cursor.get(*key) {
                cursor = next;
            } else {
                found = false;
                break;
            }
        }
        if found {
            if let Some(value) = cursor.as_u64() {
                return Some(u32::try_from(value).unwrap_or(u32::MAX));
            }
        }
    }
    None
}

fn apply_update_state(session: &mut SessionObject, data: &serde_json::Value) {
    let requested_state = hook_state(data);
    let requested_waiting_count = hook_waiting_task_count(data);
    let completes = hook_task_complete(data) == Some(true);

    if completes {
        mark_turn_complete(session);
        return;
    }

    // Completion is sticky until an explicit turn-start event. A late hook
    // from the completed turn may still carry `task_complete: false`, and
    // honoring it would let that hook resurrect the finished turn.
    match requested_state {
        Some(state) if session.task_complete && is_in_turn_state(&state) => {}
        Some(SessionState::Waiting) => {
            session.state = SessionState::Waiting;
            session.waiting_task_count =
                requested_waiting_count.unwrap_or(session.waiting_task_count);
        }
        Some(state) => {
            session.state = state;
            session.waiting_task_count = 0;
        }
        None if session.state == SessionState::NoSession => {
            session.state = SessionState::Idle;
            session.waiting_task_count = 0;
        }
        None => {
            if let Some(count) = requested_waiting_count {
                session.waiting_task_count = count;
            }
        }
    }
}

fn is_in_turn_state(state: &SessionState) -> bool {
    matches!(
        state,
        SessionState::Thinking | SessionState::ToolUse | SessionState::Compacting
    )
}

fn set_in_turn_state(session: &mut SessionObject, state: SessionState) {
    if !session.task_complete {
        session.state = state;
    }
}

fn begin_turn(session: &mut SessionObject, state: SessionState) {
    session.state = state;
    session.task_complete = false;
    session.waiting_task_count = 0;
}

fn mark_turn_complete(session: &mut SessionObject) {
    session.state = SessionState::Idle;
    session.task_complete = true;
    session.waiting_task_count = 0;
}

async fn handle_elicitation_event(
    conn: &zbus::Connection,
    agent_name: &str,
    session_id: &str,
    app_instance_id: Option<&str>,
    window_id: Option<&str>,
    request: ElicitationRequest,
) -> String {
    use tokio::sync::oneshot;
    info!(agent = %agent_name, session_id = %session_id, prompt = %request.prompt, ?request.options, "elicitation");

    let path = session_path(agent_name, session_id);
    // Goes through `update_session` so a session first seen via an elicitation
    // is still published with its transport metadata already set.
    log_zbus_result(
        update_session(conn, agent_name, session_id, |d| {
            apply_transport_metadata(d, session_id, app_instance_id, window_id);
        })
        .await,
        "update_session",
        session_id,
    );
    let iface_ref = match conn
        .object_server()
        .interface::<_, SessionObject>(&path)
        .await
    {
        Ok(r) => r,
        Err(_) => return String::new(),
    };

    let (tx, rx) = oneshot::channel();
    let request_id = next_pending_request_id();
    global_request_broker().register(request_id.clone(), tx);
    {
        let mut iface = iface_ref.get_mut().await;
        if !iface.push_pending_request(PendingRequest {
            id: request_id.clone(),
            tool_name: request.tool_name.clone(),
            prompt: request.prompt.clone(),
            detail_kind: request.detail_kind,
            detail_text: request.detail_text,
            options: request.options.clone(),
            option_descriptions: request.option_descriptions.clone(),
        }) {
            global_request_broker().remove(&request_id);
            warn!(
                agent = %agent_name,
                session_id = %session_id,
                "pending request limit reached; dropping elicitation"
            );
            return String::new();
        }
    }

    let emitter = iface_ref.signal_emitter();
    {
        let iface = iface_ref.get().await;
        if let Err(err) = iface.emit_pending_changed(emitter).await {
            warn!(%err, %session_id, "failed to emit pending request properties");
        }
    }

    let option_refs: Vec<&str> = request.options.iter().map(|s| s.as_str()).collect();
    let option_description_refs: Vec<&str> = request
        .option_descriptions
        .iter()
        .map(|s| s.as_str())
        .collect();
    log_zbus_result(
        emit_elicitation(emitter, &request.prompt, &option_refs).await,
        "emit_elicitation",
        session_id,
    );
    log_zbus_result(
        emit_elicitation_with_id(emitter, &request_id, &request.prompt, &option_refs).await,
        "emit_elicitation_with_id",
        session_id,
    );
    log_zbus_result(
        emit_elicitation_with_details(
            emitter,
            &request.prompt,
            &option_refs,
            &option_description_refs,
        )
        .await,
        "emit_elicitation_with_details",
        session_id,
    );
    log_zbus_result(
        emit_elicitation_with_id_and_details(
            emitter,
            &request_id,
            &request.prompt,
            &option_refs,
            &option_description_refs,
        )
        .await,
        "emit_elicitation_with_id_and_details",
        session_id,
    );

    let answer = match timeout(elicitation_timeout(), rx).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(_)) => {
            info!(agent = %agent_name, session_id = %session_id, "elicitation waiter was dropped before an explicit response");
            String::new()
        }
        Err(_) => {
            warn!(agent = %agent_name, session_id = %session_id, request_id = %request_id, "elicitation timed out");
            String::new()
        }
    };
    info!(agent = %agent_name, session_id = %session_id, answer = %answer, "elicitation answered");

    {
        let mut iface = iface_ref.get_mut().await;
        iface.remove_pending_request(&request_id);
        global_request_broker().remove(&request_id);
    }
    let iface = iface_ref.get().await;
    if let Err(err) = iface.emit_pending_changed(emitter).await {
        warn!(%err, %session_id, "failed to emit pending request cleanup properties");
    }

    answer
}

/// Whether a client able to answer blocking approval requests is on the bus.
///
/// Approval requests are blocking hooks: while one is pending the agent waits
/// on `RespondToElicitation` and suppresses its own prompt. If no UI owns
/// [`APPROVAL_UI_BUS_NAME`], nothing will ever answer, so the bridge must not
/// claim the prompt. A failed check is treated as "not attached" so an agent
/// is never left stuck behind a broken presence lookup.
async fn approval_ui_attached(conn: &zbus::Connection) -> bool {
    let Ok(proxy) = zbus::fdo::DBusProxy::new(conn).await else {
        return false;
    };
    let Ok(name) = zbus::names::BusName::try_from(APPROVAL_UI_BUS_NAME) else {
        return false;
    };
    proxy.name_has_owner(name).await.unwrap_or(false)
}

fn elicitation_timeout() -> Duration {
    std::env::var("AGENT_DBUS_ELICITATION_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_ELICITATION_TIMEOUT)
}

/// Retires everything asking for attention at a turn boundary.
///
/// Only ever called for events that mean the turn moved past any prompt
/// (session start/end of turn, a new user prompt, compaction), so an approval
/// request still sitting here was answered somewhere else — typically in the
/// agent's own UI, which leaves our copy of the request orphaned. Cancelling
/// releases the blocked hook instead of leaving it to time out, and clearing
/// the reasons alone would not drop `RequiresAttention`, because that is also
/// derived from the pending request list.
fn clear_pending_and_attention(session: &mut SessionObject) {
    session.cancel_pending_requests();
}

fn clear_transient_attention(session: &mut SessionObject) {
    session.clear_attention_reasons();
}

fn apply_nonblocking_attention(
    session: &mut SessionObject,
    agent_name: &str,
    session_id: &str,
    data: &serde_json::Value,
    reason: &str,
    state: SessionState,
    task_complete: bool,
) {
    if task_complete {
        mark_turn_complete(session);
    } else {
        set_in_turn_state(session, state);
    }
    session.set_attention_reason(reason);
    session.model_name = model_name(data);
    session.cwd = data["cwd"].as_str().unwrap_or("").to_string();
    apply_usage_limits(session, agent_name, session_id, data);
}

fn hook_tool_name(data: &serde_json::Value) -> String {
    data["tool_name"].as_str().unwrap_or("").to_string()
}

fn is_user_input_tool(data: &serde_json::Value) -> bool {
    matches!(
        hook_tool_name(data)
            .trim()
            .to_ascii_lowercase()
            .replace('-', "_")
            .as_str(),
        "request_user_input" | "ask_user_question"
    )
}

fn attention_reason(data: &serde_json::Value) -> String {
    data["reason"]
        .as_str()
        .or_else(|| data["kind"].as_str())
        .or_else(|| data["attention_kind"].as_str())
        .unwrap_or("attention")
        .to_string()
}

fn attention_state(data: &serde_json::Value) -> Option<SessionState> {
    data["state"].as_str().and_then(parse_session_state)
}

fn parse_session_state(state: &str) -> Option<SessionState> {
    match state.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "no-session" => Some(SessionState::NoSession),
        "idle" | "stopped" | "complete" | "completed" | "done" => Some(SessionState::Idle),
        "thinking" | "working" | "running" | "busy" => Some(SessionState::Thinking),
        "tool-use" | "tool" | "tooluse" => Some(SessionState::ToolUse),
        "compacting" | "compact" | "compressing" | "compress" => Some(SessionState::Compacting),
        "waiting" => Some(SessionState::Waiting),
        _ => None,
    }
}

fn next_pending_request_id() -> String {
    format!(
        "req-{}",
        NEXT_PENDING_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_id_accepts_codex_and_opencode_shapes() {
        assert_eq!(
            provider_id(&json!({"payload":{"thread_settings":{"model_provider_id":"openrouter"}}})),
            Some("openrouter".to_string())
        );
        assert_eq!(
            provider_id(&json!({"model":{"providerID":"openrouter"}})),
            Some("openrouter".to_string())
        );
        assert_eq!(
            provider_id(&json!({"provider_id":"openrouter"})),
            Some("openrouter".to_string())
        );
        assert_eq!(provider_id(&json!({"provider_id":"  "})), None);
        assert_eq!(provider_id(&json!({})), None);
    }

    #[test]
    fn provider_metadata_preserves_last_known_value_when_absent() {
        let mut session = SessionObject::new("codex", "session-1");
        apply_provider_metadata(
            &mut session,
            "codex",
            "session-1",
            None,
            &json!({"model_provider_id":"openrouter-personal"}),
        );
        assert_eq!(session.provider_id, "openrouter-personal");
        apply_provider_metadata(&mut session, "codex", "session-1", None, &json!({}));
        assert_eq!(session.provider_id, "openrouter-personal");
    }

    #[test]
    fn codex_thread_title_json_preserves_multiline_title() {
        let output = r#"[{"title":"first line\nsecond line"}]"#;

        assert_eq!(
            parse_codex_thread_title_json(output),
            Some("first line\nsecond line".to_string())
        );
    }

    #[test]
    fn approval_ui_bus_name_is_a_valid_well_known_name() {
        assert!(zbus::names::BusName::try_from(APPROVAL_UI_BUS_NAME).is_ok());
    }

    #[test]
    fn codex_session_index_line_parses_thread_name() {
        let line =
            r#"{"id":"session-1","thread_name":"ags agent","updated_at":"2026-06-06T01:02:13Z"}"#;

        assert_eq!(
            parse_codex_session_index_line(line),
            Some(("session-1".to_string(), "ags agent".to_string()))
        );
    }

    #[test]
    fn hook_session_title_accepts_nested_payload_name() {
        let data = json!({
            "payload": {
                "thread_name": "manual title"
            }
        });

        assert_eq!(hook_session_title(&data), Some("manual title".to_string()));
    }

    #[test]
    fn elicitation_options_include_always_allow_when_persisted_approval_is_supported() {
        let data = json!({
            "_meta": {
                "persist": ["session", "always"]
            },
            "elicitation": {
                "options": ["Allow", "Decline"]
            }
        });

        assert_eq!(
            build_elicitation_options(&data),
            vec!["Allow", "Always allow", "Decline"]
        );
    }

    #[test]
    fn elicitation_options_do_not_add_always_allow_without_persist_hint() {
        let data = json!({
            "elicitation": {
                "options": ["Allow", "Decline"]
            }
        });

        assert_eq!(build_elicitation_options(&data), vec!["Allow", "Decline"]);
    }

    #[test]
    fn elicitation_options_do_not_add_always_allow_to_non_approval_choices() {
        let data = json!({
            "elicitation": {
                "options": ["One", "Two"]
            }
        });

        assert_eq!(build_elicitation_options(&data), vec!["One", "Two"]);
    }

    #[test]
    fn permission_response_accepts_always_allow() {
        let data = json!({
            "permission_suggestions": [
                {
                    "type": "addRules",
                    "rules": [{ "toolName": "Bash", "ruleContent": "npm test" }],
                    "behavior": "allow",
                    "destination": "localSettings"
                }
            ]
        });
        let response: serde_json::Value =
            serde_json::from_str(&permission_response("claude", &data, "Always allow").unwrap())
                .unwrap();

        assert_eq!(
            response["hookSpecificOutput"]["decision"]["updatedPermissions"][0],
            data["permission_suggestions"][0]
        );
    }

    #[test]
    fn permission_options_include_always_allow() {
        let data = json!({
            "permission_suggestions": [
                {
                    "type": "addRules",
                    "rules": [{ "toolName": "Bash", "ruleContent": "npm test" }],
                    "behavior": "allow",
                    "destination": "localSettings"
                }
            ]
        });

        assert_eq!(
            build_permission_options(&data),
            vec!["Allow", "Always allow (localSettings)", "Deny"]
        );
    }

    #[test]
    fn permission_option_descriptions_explain_always_allow_suggestion() {
        let data = json!({
            "permission_suggestions": [
                {
                    "type": "addRules",
                    "rules": [{ "toolName": "Bash", "ruleContent": "npm test" }],
                    "behavior": "allow",
                    "destination": "localSettings"
                }
            ]
        });
        let options = build_permission_options(&data);

        assert_eq!(
            build_permission_option_descriptions(&data, &options),
            vec![
                "Allow only this request.",
                "Persistently allow: Bash npm test Destination: localSettings.",
                "Deny this request."
            ]
        );
    }

    #[test]
    fn codex_apply_patch_permission_detail_preserves_patch() {
        let patch =
            "*** Begin Patch\n*** Update File: example.txt\n@@\n-old\n+new\n*** End Patch\n";
        let data = json!({
            "tool_name": "apply_patch",
            "tool_input": { "command": patch }
        });

        let detail = build_permission_detail(&data);

        assert_eq!(detail.kind, "diff");
        assert_eq!(detail.text, patch);
    }

    #[test]
    fn claude_edit_permission_detail_builds_diff() {
        let data = json!({
            "tool_name": "Edit",
            "tool_input": {
                "file_path": "/tmp/example.txt",
                "old_string": "old line\nsame",
                "new_string": "new line\nsame"
            }
        });

        let detail = build_permission_detail(&data);

        assert_eq!(detail.kind, "diff");
        assert_eq!(
            detail.text,
            "--- /tmp/example.txt\n+++ /tmp/example.txt\n@@\n-old line\n-same\n+new line\n+same\n"
        );
    }

    #[test]
    fn pi_lowercase_edit_permission_detail_builds_diff() {
        let data = json!({
            "tool_name": "edit",
            "tool_input": {
                "path": "/tmp/example.txt",
                "file_path": "/tmp/example.txt",
                "old_string": "old",
                "new_string": "new"
            }
        });

        let detail = build_permission_detail(&data);

        assert_eq!(detail.kind, "diff");
        assert_eq!(
            detail.text,
            "--- /tmp/example.txt\n+++ /tmp/example.txt\n@@\n-old\n+new\n"
        );
    }

    #[test]
    fn shell_permission_detail_preserves_full_command() {
        let command = "printf 'line 1'\nprintf 'line 2'\nprintf 'line 3'";
        let data = json!({
            "tool_name": "Bash",
            "tool_input": { "command": command }
        });

        let detail = build_permission_detail(&data);

        assert_eq!(detail.kind, "command");
        assert_eq!(detail.text, command);
    }

    #[test]
    fn codex_permission_options_do_not_offer_always_allow_without_prefix_rule() {
        let data = json!({
            "hook_event_name": "PermissionRequest",
            "permission_mode": "default",
            "transcript_path": "/tmp/codex-session.jsonl"
        });

        assert_eq!(build_permission_options(&data), vec!["Allow", "Deny"]);

        let response: serde_json::Value =
            serde_json::from_str(&permission_response("codex", &data, "Always allow").unwrap())
                .unwrap();
        assert_eq!(
            response["hookSpecificOutput"]["decision"]["behavior"],
            "allow"
        );
        assert!(
            response["hookSpecificOutput"]["decision"]
                .get("execPolicyAmendment")
                .is_none()
        );
    }

    #[test]
    fn codex_permission_request_defers_to_auto_review() {
        let data = json!({
            "hook_event_name": "PermissionRequest",
            "permission_mode": "default",
            "transcript_path": "/tmp/codex-session.jsonl",
            "approvals_reviewer": "auto_review"
        });

        assert!(should_defer_codex_permission_to_auto_review("codex", &data));
    }

    #[test]
    fn codex_permission_request_shows_auto_review_denied_fallback() {
        let data = json!({
            "hook_event_name": "PermissionRequest",
            "permission_mode": "default",
            "transcript_path": "/tmp/codex-session.jsonl",
            "approvals_reviewer": "auto_review",
            "auto_review": {
                "status": "denied"
            }
        });

        assert!(!should_defer_codex_permission_to_auto_review(
            "codex", &data
        ));
    }

    #[test]
    fn codex_permission_request_does_not_defer_user_reviewer() {
        let data = json!({
            "hook_event_name": "PermissionRequest",
            "permission_mode": "default",
            "transcript_path": "/tmp/codex-session.jsonl",
            "approvals_reviewer": "user"
        });

        assert!(!should_defer_codex_permission_to_auto_review(
            "codex", &data
        ));
    }

    #[test]
    fn codex_permission_response_uses_exec_policy_amendment() {
        let data = json!({
            "hook_event_name": "PermissionRequest",
            "permission_mode": "default",
            "transcript_path": "/tmp/codex-session.jsonl",
            "prefix_rule": ["cargo", "build"]
        });

        let response: serde_json::Value =
            serde_json::from_str(&permission_response("codex", &data, "Always allow").unwrap())
                .unwrap();

        assert_eq!(
            response["hookSpecificOutput"]["decision"]["execPolicyAmendment"],
            json!(["cargo", "build"])
        );
        assert!(
            response["hookSpecificOutput"]["decision"]
                .get("updatedPermissions")
                .is_none()
        );
    }

    #[test]
    fn codex_permission_option_descriptions_explain_prefix_rule() {
        let data = json!({
            "hook_event_name": "PermissionRequest",
            "permission_mode": "default",
            "transcript_path": "/tmp/codex-session.jsonl",
            "prefix_rule": ["rm", "-rf", "/tmp/example"]
        });
        let options = build_permission_options(&data);

        assert_eq!(
            build_permission_option_descriptions(&data, &options),
            vec![
                "Allow only this request.",
                "Persistently allow commands starting with: rm -rf /tmp/example",
                "Deny this request."
            ]
        );
    }

    #[test]
    fn permission_response_maps_specific_always_allow_option() {
        let data = json!({
            "permission_suggestions": [
                {
                    "type": "addRules",
                    "rules": [{ "toolName": "Bash", "ruleContent": "npm test" }],
                    "behavior": "allow",
                    "destination": "localSettings"
                },
                {
                    "type": "addRules",
                    "rules": [{ "toolName": "Bash", "ruleContent": "npm test" }],
                    "behavior": "allow",
                    "destination": "userSettings"
                }
            ]
        });
        let response: serde_json::Value = serde_json::from_str(
            &permission_response("claude", &data, "Always allow (userSettings)").unwrap(),
        )
        .unwrap();

        assert_eq!(
            response["hookSpecificOutput"]["decision"]["updatedPermissions"][0],
            data["permission_suggestions"][1]
        );
    }

    #[test]
    fn gemini_permission_response_uses_gemini_decision_shape() {
        let allow: serde_json::Value =
            serde_json::from_str(&permission_response("gemini", &json!({}), "Allow").unwrap())
                .unwrap();
        assert_eq!(allow, json!({ "decision": "allow" }));

        let deny: serde_json::Value =
            serde_json::from_str(&permission_response("gemini-cli", &json!({}), "Deny").unwrap())
                .unwrap();
        assert_eq!(
            deny,
            json!({
                "decision": "deny",
                "reason": "User denied via popup"
            })
        );
    }

    #[test]
    fn model_name_accepts_gemini_llm_request_shape() {
        assert_eq!(
            model_name(&json!({
                "llm_request": {
                    "model": "gemini-3-pro"
                }
            })),
            "gemini-3-pro"
        );
    }

    #[test]
    fn codex_context_pct_uses_latest_token_count_window() {
        let payload = json!({
            "type": "token_count",
            "info": {
                "last_token_usage": {
                    "input_tokens": 100,
                    "total_tokens": 250
                },
                "model_context_window": 1000
            }
        });

        assert_eq!(codex_context_pct(&payload), Some(25.0));
    }

    #[test]
    fn context_pct_accepts_direct_hook_shapes() {
        assert_eq!(
            context_pct(&json!({
                "context_window": {
                    "used_percentage": 12.5
                }
            })),
            Some(12.5)
        );
        assert_eq!(
            context_pct(&json!({
                "context": {
                    "used_percent": 40.0
                }
            })),
            Some(40.0)
        );
    }

    #[test]
    fn hook_state_accepts_status_line_shapes() {
        assert!(matches!(
            hook_state(&json!({ "state": "idle" })),
            Some(SessionState::Idle)
        ));
        assert!(matches!(
            hook_state(&json!({ "status": "busy" })),
            Some(SessionState::Thinking)
        ));
        assert!(matches!(
            hook_state(&json!({ "session": { "state": "tool_use" } })),
            Some(SessionState::ToolUse)
        ));
        assert!(matches!(
            hook_state(&json!({ "payload": { "status": "compacting" } })),
            Some(SessionState::Compacting)
        ));
        assert!(hook_state(&json!({ "status": "unknown" })).is_none());
    }

    #[test]
    fn hook_task_complete_accepts_direct_and_nested_shapes() {
        assert_eq!(
            hook_task_complete(&json!({ "task_complete": true })),
            Some(true)
        );
        assert_eq!(
            hook_task_complete(&json!({ "session": { "taskComplete": false } })),
            Some(false)
        );
        assert_eq!(
            hook_task_complete(&json!({ "payload": { "task_complete": true } })),
            Some(true)
        );
        assert_eq!(
            hook_task_complete(&json!({ "task_complete": "true" })),
            None
        );
    }

    #[test]
    fn completed_hook_marks_session_idle() {
        let mut session = SessionObject::new("codex", "session-1");
        session.state = SessionState::Thinking;
        session.task_complete = false;

        apply_update_state(
            &mut session,
            &json!({ "payload": { "taskComplete": true } }),
        );

        assert!(matches!(session.state, SessionState::Idle));
        assert!(session.task_complete);
    }

    #[test]
    fn late_update_state_does_not_resurrect_a_completed_turn() {
        let mut session = SessionObject::new("codex", "session-1");
        mark_turn_complete(&mut session);

        apply_update_state(&mut session, &json!({ "status": "busy" }));
        assert!(matches!(session.state, SessionState::Idle));
        assert!(session.task_complete);

        apply_update_state(&mut session, &json!({ "task_complete": false }));
        assert!(matches!(session.state, SessionState::Idle));
        assert!(session.task_complete);
    }

    #[test]
    fn a_new_turn_clears_sticky_completion() {
        let mut session = SessionObject::new("codex", "session-1");
        mark_turn_complete(&mut session);

        begin_turn(&mut session, SessionState::Thinking);

        assert!(matches!(session.state, SessionState::Thinking));
        assert!(!session.task_complete);
    }

    #[test]
    fn late_tool_and_compact_state_do_not_override_completion() {
        let mut session = SessionObject::new("codex", "session-1");
        mark_turn_complete(&mut session);

        set_in_turn_state(&mut session, SessionState::ToolUse);
        assert!(matches!(session.state, SessionState::Idle));

        set_in_turn_state(&mut session, SessionState::Thinking);
        assert!(matches!(session.state, SessionState::Idle));

        set_in_turn_state(&mut session, SessionState::Compacting);
        assert!(matches!(session.state, SessionState::Idle));
        assert!(session.task_complete);
    }

    #[test]
    fn waiting_state_updates_after_completion_and_returns_to_idle() {
        assert!(matches!(
            hook_state(&json!({ "state": "waiting" })),
            Some(SessionState::Waiting)
        ));
        assert_eq!(SessionState::Waiting.as_str(), "waiting");

        let mut session = SessionObject::new("pi", "session-1");
        mark_turn_complete(&mut session);

        apply_update_state(
            &mut session,
            &json!({ "state": "waiting", "waiting_task_count": 3 }),
        );
        assert!(matches!(session.state, SessionState::Waiting));
        assert_eq!(session.waiting_task_count, 3);
        assert!(session.task_complete);

        apply_update_state(
            &mut session,
            &json!({ "state": "waiting", "waiting_task_count": 2 }),
        );
        assert!(matches!(session.state, SessionState::Waiting));
        assert_eq!(session.waiting_task_count, 2);

        apply_update_state(&mut session, &json!({ "state": "idle" }));
        assert!(matches!(session.state, SessionState::Idle));
        assert_eq!(session.waiting_task_count, 0);
        assert!(session.task_complete);
    }

    #[test]
    fn late_attention_alias_does_not_override_completion() {
        let mut session = SessionObject::new("codex", "session-1");
        mark_turn_complete(&mut session);

        apply_nonblocking_attention(
            &mut session,
            "codex",
            "session-1",
            &json!({ "cwd": "/tmp/project", "model": "gpt-test" }),
            "exec-approval",
            SessionState::Thinking,
            false,
        );

        assert!(matches!(session.state, SessionState::Idle));
        assert!(session.task_complete);
        assert!(session.requires_attention);
    }

    #[test]
    fn subagent_info_parses_codex_session_meta_payload() {
        let data = json!({
            "id": "child-session",
            "thread_source": "subagent",
            "agent_nickname": "Helmholtz",
            "agent_role": "explorer",
            "source": {
                "subagent": {
                    "thread_spawn": {
                        "parent_thread_id": "parent-session",
                        "depth": 1
                    }
                }
            }
        });

        assert_eq!(
            subagent_info_from_value(&data),
            Some(SubagentInfo {
                parent_session_id: "parent-session".to_string(),
                nickname: "Helmholtz".to_string(),
                role: "explorer".to_string(),
            })
        );
    }

    #[test]
    fn subagent_info_parses_nested_payload_shape() {
        let data = json!({
            "payload": {
                "thread_source": "subagent",
                "agent_nickname": "Locke",
                "agent_role": "worker",
                "source": {
                    "subagent": {
                        "thread_spawn": {
                            "parent_thread_id": "parent-session"
                        }
                    }
                }
            }
        });

        assert_eq!(
            subagent_info_from_value(&data),
            Some(SubagentInfo {
                parent_session_id: "parent-session".to_string(),
                nickname: "Locke".to_string(),
                role: "worker".to_string(),
            })
        );
    }

    #[test]
    fn subagent_info_ignores_regular_sessions() {
        let data = json!({
            "thread_source": "thread",
            "agent_nickname": "main"
        });

        assert_eq!(subagent_info_from_value(&data), None);
    }

    #[test]
    fn subagent_hooks_drop_window_linkage() {
        assert_eq!(
            transport_metadata_for_hook(
                true,
                Some("app-instance:1".to_string()),
                Some("7".to_string()),
            ),
            (None, None)
        );
        assert_eq!(
            transport_metadata_for_hook(
                false,
                Some("app-instance:1".to_string()),
                Some("7".to_string()),
            ),
            (Some("app-instance:1".to_string()), Some("7".to_string()))
        );
    }

    #[test]
    fn parses_codex_compact_log_start_and_close() {
        let start = r#"2026-05-06T02:50:09.656315Z  INFO session_loop{thread_id=019df591-2434-7e53-bbec-94ae22260f7b}:submission_dispatch{otel.name="op.dispatch.compact" submission.id="019dfb31-5d78-7ba3-87f3-569187bb5f1f" codex.op="compact"}: codex_core::session::handlers: new"#;
        let close = r#"2026-05-06T02:50:38.077064Z  INFO session_loop{thread_id=019df591-2434-7e53-bbec-94ae22260f7b}:submission_dispatch{otel.name="op.dispatch.compact" submission.id="019dfb31-5d78-7ba3-87f3-569187bb5f1f" codex.op="compact"}: codex_core::session::handlers: close time.busy=766µs time.idle=28.4s"#;

        assert_eq!(
            parse_codex_compact_log_line(start),
            Some(CodexCompactLogEvent {
                session_id: "019df591-2434-7e53-bbec-94ae22260f7b".to_string(),
                active: true
            })
        );
        assert_eq!(
            parse_codex_compact_log_line(close),
            Some(CodexCompactLogEvent {
                session_id: "019df591-2434-7e53-bbec-94ae22260f7b".to_string(),
                active: false
            })
        );
    }

    #[test]
    fn request_user_input_attention_sets_and_clears_without_pending_requests() {
        let mut session = SessionObject::new("codex", "session-1");
        let data = json!({
            "session_id": "session-1",
            "cwd": "/tmp/project",
            "model": "gpt-test"
        });

        apply_nonblocking_attention(
            &mut session,
            "codex",
            "session-1",
            &data,
            "request-user-input",
            SessionState::Thinking,
            false,
        );

        assert!(matches!(session.state, SessionState::Thinking));
        assert!(!session.task_complete);
        assert!(session.requires_attention);
        assert_eq!(session.model_name, "gpt-test");
        assert_eq!(session.cwd, "/tmp/project");
        assert_eq!(session.pending_requests.len(), 0);

        session.clear_attention_reason("request-user-input");

        assert!(!session.requires_attention);
    }

    #[test]
    fn recognizes_user_input_tool_names() {
        assert!(is_user_input_tool(&json!({
            "tool_name": "request_user_input"
        })));
        assert!(is_user_input_tool(&json!({
            "tool_name": " Ask-User-Question "
        })));
        assert!(!is_user_input_tool(&json!({ "tool_name": "Bash" })));
        assert!(!is_user_input_tool(&json!({})));
    }

    #[test]
    fn interrupt_settles_a_tool_use_session() {
        let mut session = SessionObject::new("codex", "session-1");
        session.state = SessionState::ToolUse;
        session.set_attention_reason("request-user-input");

        mark_turn_complete(&mut session);
        clear_pending_and_attention(&mut session);

        assert!(matches!(session.state, SessionState::Idle));
        assert!(session.task_complete);
        assert!(!session.requires_attention);
    }

    #[test]
    fn nonblocking_attention_tracks_independent_reasons() {
        let mut session = SessionObject::new("codex", "session-1");
        let data = json!({
            "session_id": "session-1",
            "cwd": "/tmp/project",
            "model": "gpt-test"
        });

        apply_nonblocking_attention(
            &mut session,
            "codex",
            "session-1",
            &data,
            "request-user-input",
            SessionState::Thinking,
            false,
        );
        apply_nonblocking_attention(
            &mut session,
            "codex",
            "session-1",
            &data,
            "plan-mode-prompt",
            SessionState::Idle,
            true,
        );

        session.clear_attention_reason("request-user-input");
        assert!(session.requires_attention);

        session.clear_attention_reason("plan-mode-prompt");
        assert!(!session.requires_attention);
    }

    #[test]
    fn plan_mode_prompt_attention_marks_turn_complete_idle() {
        let mut session = SessionObject::new("codex", "session-1");
        let data = json!({
            "session_id": "session-1",
            "cwd": "/tmp/project",
            "model": "gpt-test"
        });

        apply_nonblocking_attention(
            &mut session,
            "codex",
            "session-1",
            &data,
            "plan-mode-prompt",
            SessionState::Idle,
            true,
        );

        assert!(matches!(session.state, SessionState::Idle));
        assert!(session.task_complete);
        assert!(session.requires_attention);
    }
}
