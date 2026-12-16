use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::UnixListener;
use tokio::sync::Mutex;
use tracing::info;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};
use zbus::connection;

use agent_dbus_core::constants::{BUS_NAME, ROOT_PATH, socket_path};

mod dbus;
mod locus;
mod provider_usage;
mod providers;
mod request_broker;
mod service;
mod session_parents;
mod session_store;
mod socket;
mod types;

pub type EndedSessions = Arc<Mutex<ExpiringSessionSet>>;
/// Maps `<agent>:<session-id>` to the pid of the agent process owning it.
pub type SessionParents = Arc<Mutex<HashMap<String, u32>>>;

pub struct ExpiringSessionSet {
    entries: HashMap<String, Instant>,
    order: VecDeque<(String, Instant)>,
    max_entries: usize,
    ttl: Duration,
}

impl ExpiringSessionSet {
    fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            max_entries,
            ttl,
        }
    }

    pub fn insert(&mut self, key: String) {
        self.prune();
        let inserted_at = Instant::now();
        self.entries.insert(key.clone(), inserted_at);
        self.order.push_back((key, inserted_at));
        while self.entries.len() > self.max_entries {
            if let Some((expired, inserted_at)) = self.order.pop_front()
                && self.entries.get(&expired) == Some(&inserted_at)
            {
                self.entries.remove(&expired);
            }
        }
    }

    pub fn remove(&mut self, key: &str) -> bool {
        self.prune();
        self.entries.remove(key).is_some()
    }

    pub fn contains(&mut self, key: &str) -> bool {
        self.prune();
        self.entries.contains_key(key)
    }

    fn prune(&mut self) {
        let now = Instant::now();
        while let Some((key, inserted_at)) = self.order.front() {
            if now.duration_since(*inserted_at) < self.ttl {
                break;
            }
            let key = key.clone();
            let inserted_at = *inserted_at;
            self.order.pop_front();
            if self.entries.get(&key) == Some(&inserted_at) {
                self.entries.remove(&key);
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::registry()
        .with(fmt::layer())
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    info!("Starting agent D-Bus service...");

    let conn = connection::Builder::session()?
        .name(BUS_NAME)?
        .serve_at(ROOT_PATH, zbus::fdo::ObjectManager)?
        .build()
        .await?;

    info!(unique_name = ?conn.unique_name(), "D-Bus connection established");

    let socket_path = socket_path();

    let _ = std::fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path)?;
    info!(path = %socket_path.display(), "Unix socket listening");

    let ended: EndedSessions = Arc::new(Mutex::new(ExpiringSessionSet::new(
        1024,
        Duration::from_secs(10 * 60),
    )));
    let session_parents: SessionParents = Arc::new(Mutex::new(HashMap::new()));
    let linked_sessions = locus::new_linked_sessions();
    providers::codex::compact::start_codex_compact_watcher(conn.clone());
    providers::codex::title::start_codex_title_watcher(conn.clone());
    providers::codex::telemetry::start(conn.clone());
    provider_usage::start(conn.clone()).await;
    session_parents::start_parent_watcher(
        conn.clone(),
        Arc::clone(&ended),
        Arc::clone(&session_parents),
        Arc::clone(&linked_sessions),
    );

    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let conn = conn.clone();
                let ended = Arc::clone(&ended);
                let session_parents = Arc::clone(&session_parents);
                let linked_sessions = Arc::clone(&linked_sessions);
                tokio::spawn(async move {
                    service::handle_hook_connection(
                        stream,
                        conn,
                        ended,
                        session_parents,
                        linked_sessions,
                    )
                    .await;
                });
            }
            Err(e) => info!("Socket accept error: {}", e),
        }
    }
}
