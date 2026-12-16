use serde::Deserialize;

const KEY_URL: &str = "https://openrouter.ai/api/v1/key";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeyUsage {
    pub label: String,
    pub has_limit: bool,
    pub limit_usd: f64,
    pub has_limit_remaining: bool,
    pub limit_remaining_usd: f64,
    pub limit_reset: String,
    pub budgets: Vec<KeyBudget>,
    pub effective_budget: Option<KeyBudget>,
    pub include_byok_in_limit: bool,
    pub usage_usd: f64,
    pub usage_daily_usd: f64,
    pub usage_weekly_usd: f64,
    pub usage_monthly_usd: f64,
    pub byok_usage_usd: f64,
    pub byok_usage_daily_usd: f64,
    pub byok_usage_weekly_usd: f64,
    pub byok_usage_monthly_usd: f64,
    pub is_free_tier: bool,
    pub free_model_daily_used: u64,
    pub free_model_daily_limit: u64,
    pub free_model_daily_remaining: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeyBudget {
    pub scope: String,
    pub limit_usd: f64,
    pub spend_usd: f64,
    pub remaining_usd: f64,
    pub reset_interval: String,
    pub include_byok: bool,
}

#[derive(Deserialize)]
struct KeyResponse {
    data: KeyData,
}

#[derive(Deserialize)]
struct KeyData {
    #[serde(default)]
    label: String,
    limit: Option<f64>,
    limit_remaining: Option<f64>,
    #[serde(default)]
    limit_reset: Option<String>,
    #[serde(default)]
    budgets: Vec<Budget>,
    #[serde(default)]
    effective_budget: Option<Budget>,
    #[serde(default)]
    include_byok_in_limit: bool,
    #[serde(default)]
    usage: f64,
    #[serde(default)]
    usage_daily: f64,
    #[serde(default)]
    usage_weekly: f64,
    #[serde(default)]
    usage_monthly: f64,
    #[serde(default)]
    byok_usage: f64,
    #[serde(default)]
    byok_usage_daily: f64,
    #[serde(default)]
    byok_usage_weekly: f64,
    #[serde(default)]
    byok_usage_monthly: f64,
    #[serde(default)]
    is_free_tier: bool,
    free_model_daily_requests: Option<FreeModelRequests>,
}

#[derive(Deserialize)]
struct Budget {
    #[serde(default)]
    scope: String,
    #[serde(default)]
    limit_usd: f64,
    #[serde(default)]
    spend_usd: f64,
    #[serde(default)]
    remaining_usd: f64,
    #[serde(default)]
    reset_interval: Option<String>,
    #[serde(default)]
    include_byok: bool,
}

#[derive(Deserialize)]
struct FreeModelRequests {
    #[serde(default)]
    used: u64,
    #[serde(default)]
    limit: u64,
    #[serde(default)]
    remaining: u64,
}

pub async fn fetch(key: &str) -> Result<KeyUsage, FetchError> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|error| FetchError::new(None, format!("HTTP client setup failed: {error}")))?;
    let response = client
        .get(KEY_URL)
        .bearer_auth(key)
        .send()
        .await
        .map_err(|error| FetchError::new(None, format!("request failed: {error}")))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| FetchError::new(Some(status.as_u16()), format!("read failed: {error}")))?;
    if !status.is_success() {
        let message = response_error(&body).unwrap_or_else(|| status.to_string());
        return Err(FetchError::new(Some(status.as_u16()), message));
    }
    parse(&body).map_err(|error| FetchError::new(Some(status.as_u16()), error))
}

pub fn parse(body: &str) -> Result<KeyUsage, String> {
    let response: KeyResponse =
        serde_json::from_str(body).map_err(|error| format!("invalid response JSON: {error}"))?;
    let data = response.data;
    Ok(KeyUsage {
        label: safe_label(&data.label),
        has_limit: data.limit.is_some(),
        limit_usd: data.limit.unwrap_or(0.0),
        has_limit_remaining: data.limit_remaining.is_some(),
        limit_remaining_usd: data.limit_remaining.unwrap_or(0.0),
        limit_reset: data.limit_reset.unwrap_or_default(),
        budgets: data.budgets.into_iter().map(budget).collect(),
        effective_budget: data.effective_budget.map(budget),
        include_byok_in_limit: data.include_byok_in_limit,
        usage_usd: data.usage,
        usage_daily_usd: data.usage_daily,
        usage_weekly_usd: data.usage_weekly,
        usage_monthly_usd: data.usage_monthly,
        byok_usage_usd: data.byok_usage,
        byok_usage_daily_usd: data.byok_usage_daily,
        byok_usage_weekly_usd: data.byok_usage_weekly,
        byok_usage_monthly_usd: data.byok_usage_monthly,
        is_free_tier: data.is_free_tier,
        free_model_daily_used: data
            .free_model_daily_requests
            .as_ref()
            .map_or(0, |requests| requests.used),
        free_model_daily_limit: data
            .free_model_daily_requests
            .as_ref()
            .map_or(0, |requests| requests.limit),
        free_model_daily_remaining: data
            .free_model_daily_requests
            .as_ref()
            .map_or(0, |requests| requests.remaining),
    })
}

fn safe_label(label: &str) -> String {
    let label = label.trim();
    if label.starts_with("sk-or-")
        || label.starts_with("sk-")
        || label.contains("...")
        || label
            .chars()
            .filter(|character| !character.is_whitespace())
            .count()
            > 64
    {
        String::new()
    } else {
        label.to_owned()
    }
}

fn budget(value: Budget) -> KeyBudget {
    KeyBudget {
        scope: value.scope,
        limit_usd: value.limit_usd,
        spend_usd: value.spend_usd,
        remaining_usd: value.remaining_usd,
        reset_interval: value.reset_interval.unwrap_or_default(),
        include_byok: value.include_byok,
    }
}

fn response_error(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value["error"]["message"]
        .as_str()
        .or_else(|| value["error"].as_str())
        .or_else(|| value["message"].as_str())
        .map(str::to_owned)
}

#[derive(Clone, Debug)]
pub struct FetchError {
    pub status: Option<u16>,
    pub message: String,
}

impl FetchError {
    fn new(status: Option<u16>, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_limits_spend_and_free_tier() {
        let usage = parse(
            r#"{"data":{"label":"dev","limit":25.0,"limit_remaining":18.72,
            "limit_reset":"monthly","include_byok_in_limit":true,"usage":6.28,
            "usage_daily":0.42,"usage_weekly":1.91,"usage_monthly":6.28,
            "byok_usage":2.0,"byok_usage_daily":0.1,"byok_usage_weekly":0.5,
            "byok_usage_monthly":1.2,"is_free_tier":false,
            "free_model_daily_requests":{"used":3,"limit":50,"remaining":47}}}"#,
        )
        .unwrap();
        assert_eq!(usage.label, "dev");
        assert!(usage.has_limit);
        assert_eq!(usage.limit_usd, 25.0);
        assert!(usage.has_limit_remaining);
        assert_eq!(usage.limit_remaining_usd, 18.72);
        assert_eq!(usage.limit_reset, "monthly");
        assert!(usage.include_byok_in_limit);
        assert_eq!(usage.usage_daily_usd, 0.42);
        assert_eq!(usage.byok_usage_weekly_usd, 0.5);
        assert_eq!(usage.free_model_daily_remaining, 47);
    }

    #[test]
    fn suppresses_masked_or_key_like_labels() {
        let masked = parse(r#"{"data":{"label":"sk-test-abc...xyz"}}"#).unwrap();
        assert!(masked.label.is_empty());
        let named = parse(r#"{"data":{"label":"coding"}}"#).unwrap();
        assert_eq!(named.label, "coding");
    }

    #[test]
    fn null_limits_are_explicitly_absent() {
        let usage =
            parse(r#"{"data":{"label":"free","limit":null,"limit_remaining":null}}"#).unwrap();
        assert!(!usage.has_limit);
        assert!(!usage.has_limit_remaining);
        assert_eq!(usage.usage_usd, 0.0);
        assert_eq!(usage.free_model_daily_limit, 0);
        assert!(usage.budgets.is_empty());
        assert!(usage.effective_budget.is_none());
    }

    #[test]
    fn parses_effective_budget_without_identifier_material() {
        let usage = parse(
            r#"{"data":{"budgets":[{"scope":"member","guardrail_id":"internal-ref",
            "limit_usd":1000.0,"spend_usd":26.25,"remaining_usd":973.75,
            "reset_interval":"monthly","resets_at":"2027-01-01T00:00:00.000Z",
            "include_byok":true}],"effective_budget":{"scope":"member",
            "limit_usd":1000.0,"spend_usd":26.25,"remaining_usd":973.75,
            "reset_interval":"monthly","resets_at":"2027-01-01T00:00:00.000Z",
            "include_byok":true}}}"#,
        )
        .unwrap();
        let budget = usage.effective_budget.unwrap();
        assert_eq!(budget.scope, "member");
        assert_eq!(budget.limit_usd, 1000.0);
        assert_eq!(budget.spend_usd, 26.25);
        assert_eq!(budget.remaining_usd, 973.75);
        assert_eq!(budget.reset_interval, "monthly");
        assert!(budget.include_byok);
        assert_eq!(usage.budgets.len(), 1);
    }

    #[test]
    fn malformed_or_missing_data_is_an_error() {
        assert!(parse("not json").is_err());
        assert!(parse(r#"{"data":null}"#).is_err());
    }
}
