use crate::dbus::SessionObject;
use agent_dbus_core::telemetry::{TokenUsage, UsageReport, reasoning_effort};

fn token_map(value: &serde_json::Value) -> Option<TokenUsage> {
    let object = value.as_object()?;
    let mut result = TokenUsage::new();
    for key in [
        "input",
        "output",
        "cache_read_input",
        "cache_write_input",
        "reasoning_output",
        "total",
    ] {
        if let Some(value) = object.get(key) {
            result.insert(key.to_owned(), value.as_u64()?);
        }
    }
    let total = result.get("input")?.checked_add(*result.get("output")?)?;
    if result.get("total") != Some(&total) {
        return None;
    }
    Some(result)
}

/// Applies provider-neutral telemetry emitted by the OpenCode and pi bridges.
///
/// Those plugins normalize their native exclusive buckets into inclusive
/// totals. Metadata-only events never change lifecycle, and snapshots never
/// emit usage.
pub(crate) fn apply_telemetry(
    session: &mut SessionObject,
    data: &serde_json::Value,
) -> Option<UsageReport> {
    if data.get("token_usage").is_none() {
        if let Some(effort) = data.get("reasoning_effort") {
            session.reasoning_effort = reasoning_effort(effort.as_str());
        }
        if let Some(model) = data["model"]
            .as_str()
            .filter(|m| !m.is_empty() && *m != "unknown")
        {
            session.model_name = model.to_owned();
        }
    }
    if session.token_usage.is_empty() && session.usage_revision == 0 {
        if let Some(baseline) = token_map(&data["usage_baseline"]) {
            session.token_usage = baseline;
        }
    }
    let event_id = data["usage_event_id"].as_str().filter(|s| !s.is_empty())?;
    if session.usage_events.contains(event_id) {
        return None;
    }
    let delta = token_map(&data["token_usage"])?;
    let mut next = session.token_usage.clone();
    for (key, value) in &delta {
        next.insert(
            key.clone(),
            next.get(key).copied().unwrap_or(0).checked_add(*value)?,
        );
    }
    // The plugin's cumulative snapshot recovers totals after a bridge restart;
    // the live signal still contains only this unique response's consumption.
    if let Some(cumulative) = token_map(&data["cumulative_token_usage"]) {
        if cumulative
            .iter()
            .any(|(k, v)| session.token_usage.get(k).is_some_and(|old| v < old))
        {
            session.usage_epoch += 1;
        }
        next = cumulative;
    }
    session.usage_events.insert(event_id.to_owned());
    session.usage_order.push_back(event_id.to_owned());
    if session.usage_order.len() > 4096 {
        if let Some(old) = session.usage_order.pop_front() {
            session.usage_events.remove(&old);
        }
    }
    session.last_token_usage = delta.clone();
    session.token_usage = next.clone();
    session.usage_revision += 1;
    Some(UsageReport {
        epoch: session.usage_epoch,
        revision: session.usage_revision,
        timestamp: data["usage_timestamp"].as_str().unwrap_or("").to_owned(),
        turn_id: data["turn_id"].as_str().unwrap_or("").to_owned(),
        model: data["model"].as_str().unwrap_or("unknown").to_owned(),
        reasoning_effort: reasoning_effort(data["reasoning_effort"].as_str()),
        delta,
        totals: next,
    })
}
