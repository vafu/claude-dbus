use tracing::{debug, warn};

use crate::dbus::{self, SessionObject};
use crate::locus::LinkedSessions;
use crate::{EndedSessions, SessionParents};
use agent_dbus_core::path::{session_key, session_path};

pub(crate) use crate::dbus::{
    emit_elicitation, emit_elicitation_with_details, emit_elicitation_with_id,
    emit_elicitation_with_id_and_details, emit_notification,
};

pub(crate) async fn update_session(
    conn: &zbus::Connection,
    agent_name: &str,
    session_id: &str,
    f: impl FnOnce(&mut SessionObject),
) -> zbus::Result<()> {
    if agent_name == "codex" {
        crate::providers::codex::telemetry::update_hook(conn, session_id, f).await
    } else {
        dbus::update_session(conn, agent_name, session_id, f).await
    }
}

pub(crate) async fn update_existing_session(
    conn: &zbus::Connection,
    agent_name: &str,
    session_id: &str,
    f: impl FnOnce(&mut SessionObject),
) -> zbus::Result<()> {
    dbus::update_existing_session(conn, agent_name, session_id, f).await
}

pub(crate) async fn remove_session(
    conn: &zbus::Connection,
    ended: &EndedSessions,
    session_parents: &SessionParents,
    linked_sessions: &LinkedSessions,
    agent_name: &str,
    session_id: &str,
) {
    if agent_name == "codex" {
        log_zbus_result(
            crate::providers::codex::telemetry::drain(conn, session_id, true).await,
            "drain final telemetry",
            session_id,
        );
    }
    let key = session_key(agent_name, session_id);
    ended.lock().await.insert(key.clone());
    session_parents.lock().await.remove(&key);
    let linked = linked_sessions.lock().await.remove(&key);
    let path = session_path(agent_name, session_id);
    let mut app_instance_id = None;
    let mut window_id = None;
    if let Ok(iface_ref) = conn
        .object_server()
        .interface::<_, SessionObject>(&path)
        .await
    {
        let mut iface = iface_ref.get_mut().await;
        app_instance_id = non_empty(&iface.app_instance_id).map(str::to_owned);
        window_id = non_empty(&iface.window_id).map(str::to_owned);
        let cancelled = iface.cancel_pending_requests();
        if cancelled > 0 {
            debug!(%session_id, cancelled, "cancelled pending requests for removed session");
        }
    }
    if let Some(linked) = linked {
        app_instance_id = linked.app_instance_id;
        window_id = linked.window_id;
    }
    crate::locus::unlink_session(
        agent_name,
        session_id,
        app_instance_id.as_deref(),
        window_id.as_deref(),
    )
    .await;
    // Verify removal: hook connections race each other, and a concurrent
    // creator must not silently win over this removal. Bounded retries keep
    // a stuck object visible in the logs instead of lingering forever as a
    // phantom session (and phantom badge count).
    for _ in 0..3 {
        match conn.object_server().remove::<SessionObject, _>(&path).await {
            Ok(_) => {}
            Err(err) => warn!(%err, %session_id, "failed to remove session object"),
        }
        if !crate::dbus::session_exists(conn, &path).await {
            return;
        }
    }
    warn!(%session_id, "session object still present after repeated removal");
}

fn non_empty(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

pub(crate) async fn subagent_parent_session_id(
    conn: &zbus::Connection,
    agent_name: &str,
    session_id: &str,
) -> Option<String> {
    let path = session_path(agent_name, session_id);
    let Ok(iface_ref) = conn
        .object_server()
        .interface::<_, SessionObject>(&path)
        .await
    else {
        return None;
    };
    let iface = iface_ref.get().await;
    (iface.is_subagent && !iface.parent_session_id.is_empty())
        .then(|| iface.parent_session_id.clone())
}

pub(crate) fn log_zbus_result(result: zbus::Result<()>, action: &str, session_id: &str) {
    if let Err(err) = result {
        warn!(%err, %session_id, action, "D-Bus operation failed");
    }
}
