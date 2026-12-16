use serde::Deserialize;
use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};

const ANALYTICS_URL: &str = "https://openrouter.ai/api/v1/analytics/query";
const DEFAULT_WINDOW_DAYS: u32 = 30;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelUsage {
    pub model: String,
    pub provider: String,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cost_usd: f64,
    pub unpriced_requests: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub state: String,
    pub source: String,
    pub window_days: u32,
    pub models: Vec<ModelUsage>,
    pub error: String,
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    data: Option<Payload>,
    #[serde(default)]
    error: Option<ApiError>,
}

#[derive(Deserialize)]
struct ApiError {
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct Payload {
    #[serde(default)]
    data: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    #[serde(default)]
    model: String,
    #[serde(default)]
    total_usage: f64,
    #[serde(default)]
    request_count: Count,
    #[serde(default)]
    tokens_total: Count,
}

#[derive(Deserialize, Default)]
#[serde(untagged)]
enum Count {
    Number(f64),
    Text(String),
    #[default]
    Missing,
}

impl Count {
    fn value(&self) -> u64 {
        match self {
            Count::Number(value) => value.max(0.0).round() as u64,
            Count::Text(text) => text.trim().parse().unwrap_or(0),
            Count::Missing => 0,
        }
    }
}

pub async fn fetch(key: &str) -> Report {
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
    {
        Ok(client) => client,
        Err(_) => return unavailable("Analytics client setup failed."),
    };
    let body = json!({
        "metrics": ["total_usage", "request_count", "tokens_total"],
        "dimensions": ["model"],
        "time_range": { "start": iso_start(DEFAULT_WINDOW_DAYS), "end": iso_now() },
        "order_by": { "field": "total_usage", "direction": "desc" },
        "limit": 100,
    });
    let response = match client
        .post(ANALYTICS_URL)
        .bearer_auth(key)
        .json(&body)
        .send()
        .await
    {
        Ok(response) => response,
        Err(_) => return unavailable("Analytics request failed."),
    };
    let status = response.status();
    let text = match response.text().await {
        Ok(text) => text,
        Err(_) => return unavailable("Analytics response could not be read."),
    };
    if !status.is_success() {
        return if status.as_u16() == 403 {
            unavailable("A management key is required for model usage.")
        } else {
            unavailable("Analytics usage could not be read.")
        };
    }
    parse(&text)
}

pub fn parse(text: &str) -> Report {
    let envelope: Envelope = match serde_json::from_str(text) {
        Ok(envelope) => envelope,
        Err(_) => return unavailable("Analytics response could not be parsed."),
    };
    if let Some(error) = envelope.error {
        return unavailable(&safe_error(&error.message));
    }
    let Some(payload) = envelope.data else {
        return unavailable("Analytics response was empty.");
    };
    let mut models: Vec<ModelUsage> = payload
        .data
        .into_iter()
        .filter_map(|row| {
            let model = row.model.trim();
            if model.is_empty() {
                return None;
            }
            let total_tokens = row.tokens_total.value();
            Some(ModelUsage {
                model: model.to_owned(),
                provider: provider_of(model),
                requests: row.request_count.value(),
                total_tokens,
                cost_usd: row.total_usage.max(0.0),
                ..ModelUsage::default()
            })
        })
        .collect();
    models.sort_by(|left, right| {
        right
            .cost_usd
            .total_cmp(&left.cost_usd)
            .then_with(|| right.total_tokens.cmp(&left.total_tokens))
            .then_with(|| left.model.cmp(&right.model))
    });
    Report {
        state: if models.is_empty() { "empty" } else { "ok" }.to_owned(),
        source: "openrouter-analytics".to_owned(),
        window_days: DEFAULT_WINDOW_DAYS,
        models,
        error: String::new(),
    }
}

fn provider_of(model: &str) -> String {
    model
        .split_once('/')
        .map(|(provider, _)| provider.to_owned())
        .unwrap_or_default()
}

fn safe_error(message: &str) -> String {
    let message = message.trim();
    if message.is_empty() {
        "Analytics usage could not be read.".to_owned()
    } else {
        message.to_owned()
    }
}

fn unavailable(message: &str) -> Report {
    Report {
        state: "unavailable".to_owned(),
        source: "openrouter-analytics".to_owned(),
        window_days: DEFAULT_WINDOW_DAYS,
        models: Vec::new(),
        error: message.to_owned(),
    }
}

fn iso_now() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    iso_date((now / 86_400) as i64)
}

fn iso_start(window_days: u32) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let days = (now / 86_400) as i64 - i64::from(window_days);
    iso_date(days)
}

fn iso_date(days_since_epoch: i64) -> String {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}T00:00:00Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_aggregates_rows_by_model() {
        let report = parse(
            r#"{"data":{"data":[
            {"model":"openai/gpt-5","total_usage":1.25,"request_count":"10","tokens_total":"1500"},
            {"model":"openai/gpt-5","total_usage":0.75,"request_count":5,"tokens_total":500},
            {"model":"anthropic/claude","total_usage":2.0,"request_count":"2","tokens_total":"800"}
            ]}}"#,
        );
        assert_eq!(report.state, "ok");
        assert_eq!(report.source, "openrouter-analytics");
        assert_eq!(report.models.len(), 3);
        assert_eq!(report.models[0].model, "anthropic/claude");
        assert_eq!(report.models[0].provider, "anthropic");
        assert_eq!(report.models[0].cost_usd, 2.0);
        assert_eq!(report.models[1].model, "openai/gpt-5");
        assert_eq!(report.models[1].total_tokens, 1500);
    }

    #[test]
    fn management_key_requirement_is_a_safe_unavailable_report() {
        let report = parse(
            r#"{"error":{"message":"Only management keys can access analytics","code":403}}"#,
        );
        assert_eq!(report.state, "unavailable");
        assert!(report.models.is_empty());
        assert_eq!(report.error, "Only management keys can access analytics");
    }

    #[test]
    fn malformed_output_is_unavailable() {
        let report = parse("not-json secret");
        assert_eq!(report.state, "unavailable");
        assert_eq!(report.error, "Analytics response could not be parsed.");
    }

    #[test]
    fn dates_are_utc_iso() {
        assert_eq!(iso_date(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_date(19_723), "2024-01-01T00:00:00Z");
    }
}
