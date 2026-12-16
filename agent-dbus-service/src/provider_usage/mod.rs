mod analytics;
mod config;
mod openrouter;

#[cfg(test)]
mod test;
#[cfg(test)]
mod test_contract;

pub(crate) use config::key_name_for_provider;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use agent_dbus_core::{constants::PROVIDERS_PATH, path::provider_path};
use notify::{EventKind, RecursiveMode, Watcher};
use tokio::sync::{Mutex, RwLock};
use tracing::{info, warn};
use zbus::{interface, object_server::SignalEmitter};

use self::{
    analytics::{ModelUsage, Report as AnalyticsReport},
    config::{AccountConfig, config_path, read_key},
    openrouter::{FetchError, KeyBudget, KeyUsage},
};

const BACKOFF_MINUTES: [u64; 5] = [1, 2, 5, 10, 30];
const RELOAD_DEBOUNCE: Duration = Duration::from_millis(200);

#[derive(Clone, Debug, Default, PartialEq)]
struct ProviderSnapshot {
    id: String,
    name: String,
    kind: String,
    enabled: bool,
    state: String,
    label: String,
    has_limit: bool,
    limit_usd: f64,
    has_limit_remaining: bool,
    limit_remaining_usd: f64,
    limit_reset: String,
    budgets: Vec<KeyBudget>,
    effective_budget: Option<KeyBudget>,
    model_usage: Vec<ModelUsage>,
    model_usage_state: String,
    model_usage_source: String,
    model_usage_window_days: u32,
    model_usage_error: String,
    include_byok_in_limit: bool,
    usage_usd: f64,
    usage_daily_usd: f64,
    usage_weekly_usd: f64,
    usage_monthly_usd: f64,
    byok_usage_usd: f64,
    byok_usage_daily_usd: f64,
    byok_usage_weekly_usd: f64,
    byok_usage_monthly_usd: f64,
    is_free_tier: bool,
    free_model_daily_used: u64,
    free_model_daily_limit: u64,
    free_model_daily_remaining: u64,
    last_attempt_unix: u64,
    last_success_unix: u64,
    last_http_status: u16,
    refresh_error: String,
    stale: bool,
    revision: u64,
}

impl ProviderSnapshot {
    fn from_config(account: &AccountConfig) -> Self {
        Self {
            id: account.id.clone(),
            name: account.name.clone(),
            kind: account.kind.clone(),
            enabled: account.enabled,
            state: if account.enabled {
                "pending"
            } else {
                "disabled"
            }
            .to_owned(),
            ..Self::default()
        }
    }

    fn apply_usage(&mut self, usage: &KeyUsage, now: u64) {
        self.label = usage.label.clone();
        self.has_limit = usage.has_limit;
        self.limit_usd = usage.limit_usd;
        self.has_limit_remaining = usage.has_limit_remaining;
        self.limit_remaining_usd = usage.limit_remaining_usd;
        self.limit_reset = usage.limit_reset.clone();
        self.budgets = usage.budgets.clone();
        self.effective_budget = usage.effective_budget.clone();
        self.include_byok_in_limit = usage.include_byok_in_limit;
        self.usage_usd = usage.usage_usd;
        self.usage_daily_usd = usage.usage_daily_usd;
        self.usage_weekly_usd = usage.usage_weekly_usd;
        self.usage_monthly_usd = usage.usage_monthly_usd;
        self.byok_usage_usd = usage.byok_usage_usd;
        self.byok_usage_daily_usd = usage.byok_usage_daily_usd;
        self.byok_usage_weekly_usd = usage.byok_usage_weekly_usd;
        self.byok_usage_monthly_usd = usage.byok_usage_monthly_usd;
        self.is_free_tier = usage.is_free_tier;
        self.free_model_daily_used = usage.free_model_daily_used;
        self.free_model_daily_limit = usage.free_model_daily_limit;
        self.free_model_daily_remaining = usage.free_model_daily_remaining;
        self.state = "ok".to_owned();
        self.refresh_error.clear();
        self.last_http_status = 200;
        self.last_success_unix = now;
        self.last_attempt_unix = now;
        self.stale = false;
    }

    fn apply_analytics(&mut self, report: &AnalyticsReport) {
        self.model_usage = report.models.clone();
        self.model_usage_state = report.state.clone();
        self.model_usage_source = report.source.clone();
        self.model_usage_window_days = report.window_days;
        self.model_usage_error = report.error.clone();
    }

    fn apply_error(&mut self, error: &FetchError, now: u64) {
        self.state = "error".to_owned();
        self.refresh_error = error.message.clone();
        self.last_http_status = error.status.unwrap_or(0);
        self.last_attempt_unix = now;
    }
}

struct RuntimeState {
    revision: u64,
    config_error: String,
    last_reload_unix: u64,
    accounts: Vec<AccountConfig>,
    providers: BTreeMap<String, ProviderSnapshot>,
    failures: HashMap<String, usize>,
    next_attempt: HashMap<String, Instant>,
}

impl Default for RuntimeState {
    fn default() -> Self {
        Self {
            revision: 0,
            config_error: String::new(),
            last_reload_unix: 0,
            accounts: Vec::new(),
            providers: BTreeMap::new(),
            failures: HashMap::new(),
            next_attempt: HashMap::new(),
        }
    }
}

struct Inner {
    connection: zbus::Connection,
    config_path: PathBuf,
    state: RwLock<RuntimeState>,
    reload_lock: Mutex<()>,
    refresh_locks: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

#[derive(Clone)]
pub struct ProviderManager {
    inner: Arc<Inner>,
}

static GLOBAL: OnceLock<ProviderManager> = OnceLock::new();

pub fn global() -> Option<&'static ProviderManager> {
    GLOBAL.get()
}

pub async fn start(connection: zbus::Connection) {
    let manager = ProviderManager {
        inner: Arc::new(Inner {
            connection: connection.clone(),
            config_path: config_path(),
            state: RwLock::new(RuntimeState::default()),
            reload_lock: Mutex::new(()),
            refresh_locks: std::sync::Mutex::new(HashMap::new()),
        }),
    };
    let _ = GLOBAL.set(manager.clone());

    connection
        .object_server()
        .at(PROVIDERS_PATH, ProvidersManager)
        .await
        .ok();

    let poll = manager.clone();
    tokio::spawn(async move {
        poll.run().await;
    });
    let watch = manager.clone();
    tokio::spawn(async move {
        watch.watch_config().await;
    });
}

impl ProviderManager {
    async fn reload(&self) {
        let _guard = self.inner.reload_lock.lock().await;
        let loaded = config::load(&self.inner.config_path);
        let now = unix_now();
        match loaded {
            Ok(accounts) => {
                let (loaded_ids, changed, removed, object_updates) = {
                    let mut state = self.inner.state.write().await;
                    let configured: HashSet<_> =
                        accounts.iter().map(|account| account.id.clone()).collect();
                    let previous_accounts: HashMap<_, _> = state
                        .accounts
                        .iter()
                        .map(|account| (account.id.clone(), account.clone()))
                        .collect();
                    let previous: Vec<String> = state.providers.keys().cloned().collect();
                    let mut changed = Vec::new();
                    let mut object_updates = Vec::new();
                    for account in &accounts {
                        let account_changed = previous_accounts
                            .get(&account.id)
                            .is_none_or(|previous| previous != account);
                        let snapshot = state
                            .providers
                            .entry(account.id.clone())
                            .or_insert_with(|| ProviderSnapshot::from_config(account));
                        let before = snapshot.clone();
                        if snapshot.name != account.name
                            || snapshot.kind != account.kind
                            || snapshot.enabled != account.enabled
                        {
                            snapshot.name = account.name.clone();
                            snapshot.kind = account.kind.clone();
                            snapshot.enabled = account.enabled;
                            snapshot.state = if account.enabled {
                                "pending"
                            } else {
                                "disabled"
                            }
                            .to_owned();
                            snapshot.revision = snapshot.revision.saturating_add(1);
                        }
                        if snapshot != &before {
                            object_updates.push((account.id.clone(), before));
                        }
                        if account_changed {
                            changed.push(account.id.clone());
                        }
                        if account.enabled {
                            if account_changed {
                                state
                                    .next_attempt
                                    .insert(account.id.clone(), Instant::now());
                            } else {
                                state
                                    .next_attempt
                                    .entry(account.id.clone())
                                    .or_insert_with(Instant::now);
                            }
                        } else {
                            state.next_attempt.remove(&account.id);
                            state.failures.remove(&account.id);
                            if let Some(snapshot) = state.providers.get_mut(&account.id) {
                                snapshot.stale = false;
                            }
                        }
                    }
                    let removed: Vec<String> = previous
                        .into_iter()
                        .filter(|id| !configured.contains(id))
                        .collect();
                    for id in &removed {
                        state.providers.remove(id);
                        state.failures.remove(id);
                        state.next_attempt.remove(id);
                    }
                    state.accounts = accounts.clone();
                    state.config_error.clear();
                    state.last_reload_unix = now;
                    state.revision = state.revision.saturating_add(1);
                    (
                        state.providers.keys().cloned().collect::<Vec<_>>(),
                        changed,
                        removed,
                        object_updates,
                    )
                };
                info!(providers = loaded_ids.len(), "provider registry loaded");
                for id in &removed {
                    let path = provider_path(id);
                    let _ = self
                        .inner
                        .connection
                        .object_server()
                        .remove::<ProviderObject, _>(&path)
                        .await;
                }
                for self_id in loaded_ids {
                    self.ensure_provider_object(&self_id).await;
                }
                for (id, before) in object_updates {
                    self.sync_provider_object(&id, &before).await;
                }
                for id in changed {
                    self.refresh_provider(&id).await;
                }
            }
            Err(error) => {
                warn!(%error, path = %self.inner.config_path.display(), "provider registry invalid; keeping last good config");
                let mut state = self.inner.state.write().await;
                state.config_error = error;
                state.last_reload_unix = now;
                state.revision = state.revision.saturating_add(1);
            }
        }
        self.emit_manager_changed().await;
    }

    async fn ensure_provider_object(&self, id: &str) {
        let path = provider_path(id);
        if self
            .inner
            .connection
            .object_server()
            .interface::<_, ProviderObject>(&path)
            .await
            .is_ok()
        {
            return;
        }
        let Some(snapshot) = self.provider(id).await else {
            return;
        };
        let object = ProviderObject {
            id: id.to_owned(),
            snapshot: snapshot.clone(),
        };
        if self
            .inner
            .connection
            .object_server()
            .at(&path, object)
            .await
            .is_ok()
        {
            let _ = self
                .emit_provider_changed(id, &ProviderSnapshot::default())
                .await;
        }
    }

    async fn sync_provider_object(&self, id: &str, before: &ProviderSnapshot) {
        let Some(after) = self.provider(id).await else {
            return;
        };
        let path = provider_path(id);
        if let Ok(iface) = self
            .inner
            .connection
            .object_server()
            .interface::<_, ProviderObject>(&path)
            .await
        {
            {
                let mut object = iface.get_mut().await;
                object.id = after.id.clone();
                object.snapshot = after.clone();
            }
            let _ = self
                .emit_provider_iface_changed(&iface, before, &after)
                .await;
        } else {
            self.ensure_provider_object(id).await;
        }
    }

    async fn emit_provider_changed(&self, id: &str, before: &ProviderSnapshot) -> zbus::Result<()> {
        let path = provider_path(id);
        let iface = self
            .inner
            .connection
            .object_server()
            .interface::<_, ProviderObject>(&path)
            .await?;
        let after = iface.get().await.snapshot.clone();
        self.emit_provider_iface_changed(&iface, before, &after)
            .await
    }

    async fn emit_provider_iface_changed(
        &self,
        iface: &zbus::object_server::InterfaceRef<ProviderObject>,
        before: &ProviderSnapshot,
        after: &ProviderSnapshot,
    ) -> zbus::Result<()> {
        let emitter = iface.signal_emitter();
        let iface = iface.get().await;
        if before.name != after.name {
            iface.name_changed(&emitter).await?;
        }
        if before.kind != after.kind {
            iface.kind_changed(&emitter).await?;
        }
        if before.enabled != after.enabled {
            iface.enabled_changed(&emitter).await?;
        }
        if before.state != after.state {
            iface.state_changed(&emitter).await?;
        }
        if before.label != after.label {
            iface.label_changed(&emitter).await?;
        }
        if before.has_limit != after.has_limit {
            iface.has_limit_changed(&emitter).await?;
        }
        if before.limit_usd != after.limit_usd {
            iface.limit_usd_changed(&emitter).await?;
        }
        if before.has_limit_remaining != after.has_limit_remaining {
            iface.has_limit_remaining_changed(&emitter).await?;
        }
        if before.limit_remaining_usd != after.limit_remaining_usd {
            iface.limit_remaining_usd_changed(&emitter).await?;
        }
        if before.limit_reset != after.limit_reset {
            iface.limit_reset_changed(&emitter).await?;
        }
        if before.include_byok_in_limit != after.include_byok_in_limit {
            iface.include_byok_in_limit_changed(&emitter).await?;
        }
        if before.budgets != after.budgets {
            iface.budgets_changed(&emitter).await?;
        }
        if before.effective_budget != after.effective_budget {
            iface.effective_budget_changed(&emitter).await?;
        }
        if before.model_usage != after.model_usage {
            iface.model_usage_changed(&emitter).await?;
        }
        if before.model_usage_state != after.model_usage_state {
            iface.model_usage_state_changed(&emitter).await?;
        }
        if before.model_usage_source != after.model_usage_source {
            iface.model_usage_source_changed(&emitter).await?;
        }
        if before.model_usage_window_days != after.model_usage_window_days {
            iface.model_usage_window_days_changed(&emitter).await?;
        }
        if before.model_usage_error != after.model_usage_error {
            iface.model_usage_error_changed(&emitter).await?;
        }
        if before.usage_usd != after.usage_usd {
            iface.usage_usd_changed(&emitter).await?;
        }
        if before.usage_daily_usd != after.usage_daily_usd {
            iface.usage_daily_usd_changed(&emitter).await?;
        }
        if before.usage_weekly_usd != after.usage_weekly_usd {
            iface.usage_weekly_usd_changed(&emitter).await?;
        }
        if before.usage_monthly_usd != after.usage_monthly_usd {
            iface.usage_monthly_usd_changed(&emitter).await?;
        }
        if before.byok_usage_usd != after.byok_usage_usd {
            iface.byok_usage_usd_changed(&emitter).await?;
        }
        if before.byok_usage_daily_usd != after.byok_usage_daily_usd {
            iface.byok_usage_daily_usd_changed(&emitter).await?;
        }
        if before.byok_usage_weekly_usd != after.byok_usage_weekly_usd {
            iface.byok_usage_weekly_usd_changed(&emitter).await?;
        }
        if before.byok_usage_monthly_usd != after.byok_usage_monthly_usd {
            iface.byok_usage_monthly_usd_changed(&emitter).await?;
        }
        if before.is_free_tier != after.is_free_tier {
            iface.is_free_tier_changed(&emitter).await?;
        }
        if before.free_model_daily_used != after.free_model_daily_used {
            iface.free_model_daily_used_changed(&emitter).await?;
        }
        if before.free_model_daily_limit != after.free_model_daily_limit {
            iface.free_model_daily_limit_changed(&emitter).await?;
        }
        if before.free_model_daily_remaining != after.free_model_daily_remaining {
            iface.free_model_daily_remaining_changed(&emitter).await?;
        }
        if before.last_attempt_unix != after.last_attempt_unix {
            iface.last_attempt_unix_changed(&emitter).await?;
        }
        if before.last_success_unix != after.last_success_unix {
            iface.last_success_unix_changed(&emitter).await?;
        }
        if before.last_http_status != after.last_http_status {
            iface.last_http_status_changed(&emitter).await?;
        }
        if before.refresh_error != after.refresh_error {
            iface.refresh_error_changed(&emitter).await?;
        }
        if before.stale != after.stale {
            iface.stale_changed(&emitter).await?;
        }
        if before.revision != after.revision {
            iface.revision_changed(&emitter).await?;
        }
        Ok(())
    }

    async fn emit_manager_changed(&self) {
        let interface = self
            .inner
            .connection
            .object_server()
            .interface::<_, ProvidersManager>(PROVIDERS_PATH)
            .await;
        if let Ok(iface) = interface {
            let emitter = iface.signal_emitter();
            let iface = iface.get().await;
            let _ = iface.provider_ids_changed(&emitter).await;
            let _ = iface.provider_paths_changed(&emitter).await;
            let _ = iface.revision_changed(&emitter).await;
            let _ = iface.config_error_changed(&emitter).await;
            let _ = iface.last_reload_unix_changed(&emitter).await;
        }
    }

    async fn ids(&self) -> Vec<String> {
        self.inner
            .state
            .read()
            .await
            .providers
            .keys()
            .cloned()
            .collect()
    }

    async fn provider(&self, id: &str) -> Option<ProviderSnapshot> {
        self.inner.state.read().await.providers.get(id).cloned()
    }

    async fn manager_view(&self) -> (Vec<String>, Vec<String>, u64, String, u64) {
        let state = self.inner.state.read().await;
        let ids: Vec<String> = state.providers.keys().cloned().collect();
        let paths = ids.iter().map(|id| provider_path(id).to_string()).collect();
        (
            ids,
            paths,
            state.revision,
            state.config_error.clone(),
            state.last_reload_unix,
        )
    }

    async fn refresh_provider(&self, id: &str) {
        let lock = {
            let mut locks = self
                .inner
                .refresh_locks
                .lock()
                .expect("refresh lock poisoned");
            locks
                .entry(id.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        let (account, previous) = {
            let state = self.inner.state.read().await;
            (
                state
                    .accounts
                    .iter()
                    .find(|account| account.id == id)
                    .cloned(),
                state.providers.get(id).cloned().unwrap_or_default(),
            )
        };
        let Some(account) = account else {
            return;
        };
        if !account.enabled {
            return;
        }
        let now = unix_now();
        let result = match read_key(&account.key_file) {
            Ok(key) => openrouter::fetch(&key).await,
            Err(error) => Err(FetchError {
                status: None,
                message: error,
            }),
        };
        let analytics = match account.management_key_file.as_ref() {
            Some(path) => match read_key(path) {
                Ok(key) => Some(analytics::fetch(&key).await),
                Err(error) => Some(AnalyticsReport {
                    state: "unavailable".to_owned(),
                    source: "openrouter-analytics".to_owned(),
                    window_days: 30,
                    models: Vec::new(),
                    error,
                }),
            },
            None => None,
        };
        {
            let mut state = self.inner.state.write().await;
            let Some(snapshot) = state.providers.get_mut(id) else {
                return;
            };
            let succeeded = match result {
                Ok(usage) => {
                    snapshot.apply_usage(&usage, now);
                    if let Some(report) = &analytics {
                        snapshot.apply_analytics(report);
                    }
                    state.failures.remove(id);
                    true
                }
                Err(error) => {
                    snapshot.apply_error(&error, now);
                    let failures = state.failures.entry(id.to_owned()).or_default();
                    *failures = (*failures + 1).min(BACKOFF_MINUTES.len());
                    let delay = Duration::from_secs(
                        BACKOFF_MINUTES
                            .get(*failures - 1)
                            .copied()
                            .unwrap_or(*BACKOFF_MINUTES.last().unwrap())
                            * 60,
                    );
                    state
                        .next_attempt
                        .insert(id.to_owned(), Instant::now() + delay);
                    false
                }
            };
            if succeeded {
                let interval = Duration::from_secs(account.refresh_seconds);
                state
                    .next_attempt
                    .insert(id.to_owned(), Instant::now() + interval);
            }
            if let Some(snapshot) = state.providers.get_mut(id) {
                snapshot.revision = snapshot.revision.saturating_add(1);
            }
        }
        self.sync_provider_object(id, &previous).await;
        let path = provider_path(id);
        if let Ok(iface) = self
            .inner
            .connection
            .object_server()
            .interface::<_, ProviderObject>(&path)
            .await
        {
            let revision = self
                .provider(id)
                .await
                .map_or(0, |snapshot| snapshot.revision);
            let _ = ProviderObject::refreshed(iface.signal_emitter(), revision).await;
        }
    }

    async fn refresh_all(&self) {
        let ids = self.ids().await;
        for id in ids {
            self.refresh_provider(&id).await;
        }
        self.emit_manager_changed().await;
    }

    async fn run(&self) {
        self.reload().await;
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            self.refresh_stale_flags().await;
            let due: Vec<String> = {
                let state = self.inner.state.read().await;
                state
                    .accounts
                    .iter()
                    .filter(|account| account.enabled)
                    .filter(|account| {
                        state
                            .next_attempt
                            .get(&account.id)
                            .is_none_or(|at| *at <= Instant::now())
                    })
                    .map(|account| account.id.clone())
                    .collect()
            };
            for id in due {
                self.refresh_provider(&id).await;
            }
        }
    }

    async fn refresh_stale_flags(&self) {
        let now = unix_now();
        let changed: Vec<(String, ProviderSnapshot)> = {
            let mut state = self.inner.state.write().await;
            let intervals: HashMap<String, u64> = state
                .accounts
                .iter()
                .filter(|account| account.enabled)
                .map(|account| (account.id.clone(), account.refresh_seconds))
                .collect();
            state
                .providers
                .iter_mut()
                .filter_map(|(id, snapshot)| {
                    if !snapshot.enabled {
                        if !snapshot.stale {
                            return None;
                        }
                        let before = snapshot.clone();
                        snapshot.stale = false;
                        snapshot.revision = snapshot.revision.saturating_add(1);
                        return Some((id.clone(), before));
                    }
                    let interval = intervals.get(id.as_str()).copied().unwrap_or(300);
                    let stale = snapshot.last_success_unix == 0
                        || now.saturating_sub(snapshot.last_success_unix)
                            > interval.saturating_mul(2);
                    if snapshot.stale == stale {
                        return None;
                    }
                    let before = snapshot.clone();
                    snapshot.stale = stale;
                    snapshot.revision = snapshot.revision.saturating_add(1);
                    Some((id.clone(), before))
                })
                .collect()
        };
        for (id, before) in changed {
            self.sync_provider_object(&id, &before).await;
        }
    }

    async fn watch_config(&self) {
        let config = self.inner.config_path.clone();
        let dir = config
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            if let Ok(event) = event
                && !matches!(event.kind, EventKind::Access(_))
            {
                let _ = tx.send(());
            }
        });
        let Ok(mut watcher) = watcher else {
            warn!("cannot start provider config watcher");
            return;
        };
        if let Err(error) = watcher.watch(&dir, RecursiveMode::NonRecursive) {
            warn!(%error, path = %dir.display(), "cannot watch provider config directory");
            return;
        }
        let _watcher = watcher;
        while rx.recv().await.is_some() {
            tokio::time::sleep(RELOAD_DEBOUNCE).await;
            while rx.try_recv().is_ok() {}
            self.reload().await;
        }
        let _ = config;
    }
}

pub struct ProvidersManager;

#[interface(name = "io.github.AgentDBus1.Providers")]
impl ProvidersManager {
    #[zbus(property)]
    async fn provider_ids(&self) -> Vec<String> {
        manager().manager_view().await.0
    }

    #[zbus(property)]
    async fn provider_paths(&self) -> Vec<String> {
        manager().manager_view().await.1
    }

    #[zbus(property)]
    async fn revision(&self) -> u64 {
        manager().manager_view().await.2
    }

    #[zbus(property)]
    async fn config_error(&self) -> String {
        manager().manager_view().await.3
    }

    #[zbus(property)]
    async fn last_reload_unix(&self) -> u64 {
        manager().manager_view().await.4
    }

    async fn refresh_all(&self) {
        manager().refresh_all().await;
    }

    async fn refresh_provider(&self, id: &str) {
        manager().refresh_provider(id).await;
    }

    async fn reload_config(&self) {
        manager().reload().await;
    }
}

pub struct ProviderObject {
    id: String,
    snapshot: ProviderSnapshot,
}

#[interface(name = "io.github.AgentDBus1.Provider")]
impl ProviderObject {
    #[zbus(property)]
    fn id(&self) -> &str {
        &self.id
    }

    #[zbus(property)]
    fn name(&self) -> String {
        self.snapshot.name.clone()
    }

    #[zbus(property)]
    fn kind(&self) -> String {
        self.snapshot.kind.clone()
    }

    #[zbus(property)]
    fn enabled(&self) -> bool {
        self.snapshot.enabled
    }

    #[zbus(property)]
    fn state(&self) -> String {
        self.snapshot.state.clone()
    }

    #[zbus(property)]
    fn label(&self) -> String {
        self.snapshot.label.clone()
    }

    #[zbus(property)]
    fn has_limit(&self) -> bool {
        self.snapshot.has_limit
    }

    #[zbus(property)]
    fn limit_usd(&self) -> f64 {
        self.snapshot.limit_usd
    }

    #[zbus(property)]
    fn has_limit_remaining(&self) -> bool {
        self.snapshot.has_limit_remaining
    }

    #[zbus(property)]
    fn limit_remaining_usd(&self) -> f64 {
        self.snapshot.limit_remaining_usd
    }

    #[zbus(property)]
    fn limit_reset(&self) -> String {
        self.snapshot.limit_reset.clone()
    }

    #[zbus(property)]
    fn include_byok_in_limit(&self) -> bool {
        self.snapshot.include_byok_in_limit
    }

    #[zbus(property)]
    fn budgets(&self) -> Vec<(String, f64, f64, f64, String, bool)> {
        budget_rows(&self.snapshot)
    }

    #[zbus(property)]
    fn effective_budget(&self) -> Vec<(String, f64, f64, f64, String, bool)> {
        effective_budget_row(&self.snapshot)
    }
    #[zbus(property)]
    fn model_usage(&self) -> Vec<(String, String, u64, u64, u64, u64, f64, u64)> {
        model_usage_rows(&self.snapshot)
    }

    #[zbus(property)]
    fn model_usage_state(&self) -> String {
        self.snapshot.model_usage_state.clone()
    }

    #[zbus(property)]
    fn model_usage_source(&self) -> String {
        self.snapshot.model_usage_source.clone()
    }

    #[zbus(property)]
    fn model_usage_window_days(&self) -> u32 {
        self.snapshot.model_usage_window_days
    }

    #[zbus(property)]
    fn model_usage_error(&self) -> String {
        self.snapshot.model_usage_error.clone()
    }

    #[zbus(property)]
    fn usage_usd(&self) -> f64 {
        self.snapshot.usage_usd
    }

    #[zbus(property)]
    fn usage_daily_usd(&self) -> f64 {
        self.snapshot.usage_daily_usd
    }

    #[zbus(property)]
    fn usage_weekly_usd(&self) -> f64 {
        self.snapshot.usage_weekly_usd
    }

    #[zbus(property)]
    fn usage_monthly_usd(&self) -> f64 {
        self.snapshot.usage_monthly_usd
    }

    #[zbus(property)]
    fn byok_usage_usd(&self) -> f64 {
        self.snapshot.byok_usage_usd
    }

    #[zbus(property)]
    fn byok_usage_daily_usd(&self) -> f64 {
        self.snapshot.byok_usage_daily_usd
    }

    #[zbus(property)]
    fn byok_usage_weekly_usd(&self) -> f64 {
        self.snapshot.byok_usage_weekly_usd
    }

    #[zbus(property)]
    fn byok_usage_monthly_usd(&self) -> f64 {
        self.snapshot.byok_usage_monthly_usd
    }

    #[zbus(property)]
    fn is_free_tier(&self) -> bool {
        self.snapshot.is_free_tier
    }

    #[zbus(property)]
    fn free_model_daily_used(&self) -> u64 {
        self.snapshot.free_model_daily_used
    }

    #[zbus(property)]
    fn free_model_daily_limit(&self) -> u64 {
        self.snapshot.free_model_daily_limit
    }

    #[zbus(property)]
    fn free_model_daily_remaining(&self) -> u64 {
        self.snapshot.free_model_daily_remaining
    }

    #[zbus(property)]
    fn last_attempt_unix(&self) -> u64 {
        self.snapshot.last_attempt_unix
    }

    #[zbus(property)]
    fn last_success_unix(&self) -> u64 {
        self.snapshot.last_success_unix
    }

    #[zbus(property)]
    fn last_http_status(&self) -> u16 {
        self.snapshot.last_http_status
    }

    #[zbus(property)]
    fn refresh_error(&self) -> String {
        self.snapshot.refresh_error.clone()
    }

    #[zbus(property)]
    fn stale(&self) -> bool {
        self.snapshot.stale
    }

    #[zbus(property)]
    fn revision(&self) -> u64 {
        self.snapshot.revision
    }

    async fn refresh(&self) {
        manager().refresh_provider(&self.id).await;
    }

    #[zbus(signal)]
    async fn refreshed(emitter: &SignalEmitter<'_>, revision: u64) -> zbus::Result<()>;
}

fn manager() -> &'static ProviderManager {
    global().expect("provider manager is initialized at service startup")
}

fn budget_rows(snapshot: &ProviderSnapshot) -> Vec<(String, f64, f64, f64, String, bool)> {
    snapshot
        .budgets
        .iter()
        .map(|budget| {
            (
                budget.scope.clone(),
                budget.limit_usd,
                budget.spend_usd,
                budget.remaining_usd,
                budget.reset_interval.clone(),
                budget.include_byok,
            )
        })
        .collect()
}

fn effective_budget_row(snapshot: &ProviderSnapshot) -> Vec<(String, f64, f64, f64, String, bool)> {
    snapshot
        .effective_budget
        .as_ref()
        .map(|budget| {
            (
                budget.scope.clone(),
                budget.limit_usd,
                budget.spend_usd,
                budget.remaining_usd,
                budget.reset_interval.clone(),
                budget.include_byok,
            )
        })
        .into_iter()
        .collect()
}

fn model_usage_rows(
    snapshot: &ProviderSnapshot,
) -> Vec<(String, String, u64, u64, u64, u64, f64, u64)> {
    snapshot
        .model_usage
        .iter()
        .map(|usage| {
            (
                usage.model.clone(),
                usage.provider.clone(),
                usage.requests,
                usage.input_tokens,
                usage.output_tokens,
                usage.total_tokens,
                usage.cost_usd,
                usage.unpriced_requests,
            )
        })
        .collect()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> AccountConfig {
        AccountConfig {
            id: "personal".to_owned(),
            name: "Personal".to_owned(),
            kind: "openrouter".to_owned(),
            key_file: PathBuf::from("/tmp/key"),
            key_name: "key".to_owned(),
            management_key_file: None,
            enabled: true,
            refresh_seconds: 300,
        }
    }

    fn usage() -> KeyUsage {
        KeyUsage {
            label: "dev".to_owned(),
            has_limit: true,
            limit_usd: 25.0,
            has_limit_remaining: true,
            limit_remaining_usd: 18.0,
            usage_usd: 7.0,
            ..KeyUsage::default()
        }
    }

    #[test]
    fn success_updates_spend_and_clears_error_state() {
        let mut snapshot = ProviderSnapshot::from_config(&account());
        snapshot.refresh_error = "old".to_owned();
        snapshot.last_http_status = 500;
        snapshot.stale = true;
        snapshot.apply_usage(&usage(), 100);
        assert_eq!(snapshot.state, "ok");
        assert_eq!(snapshot.last_success_unix, 100);
        assert_eq!(snapshot.last_http_status, 200);
        assert_eq!(snapshot.usage_usd, 7.0);
        assert!(snapshot.refresh_error.is_empty());
        assert!(!snapshot.stale);
    }

    #[test]
    fn errors_retain_last_successful_snapshot() {
        let mut snapshot = ProviderSnapshot::from_config(&account());
        snapshot.apply_usage(&usage(), 100);
        snapshot.apply_error(
            &FetchError {
                status: Some(429),
                message: "rate limited".to_owned(),
            },
            200,
        );
        assert_eq!(snapshot.state, "error");
        assert_eq!(snapshot.usage_usd, 7.0);
        assert_eq!(snapshot.last_success_unix, 100);
        assert_eq!(snapshot.last_attempt_unix, 200);
        assert_eq!(snapshot.last_http_status, 429);
        assert_eq!(snapshot.refresh_error, "rate limited");
    }

    #[test]
    fn disabled_provider_starts_disabled() {
        let mut account = account();
        account.enabled = false;
        let snapshot = ProviderSnapshot::from_config(&account);
        assert_eq!(snapshot.state, "disabled");
        assert!(!snapshot.enabled);
    }
}
