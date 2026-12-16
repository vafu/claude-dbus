use super::{ProviderObject, ProviderSnapshot};

pub(super) fn contract_provider_snapshot() -> ProviderSnapshot {
    let account = super::config::AccountConfig {
        id: "example".to_owned(),
        name: "Example".to_owned(),
        kind: "openrouter".to_owned(),
        key_file: super::PathBuf::from("unused"),
        key_name: "unused".to_owned(),
        management_key_file: None,
        enabled: true,
        refresh_seconds: 300,
    };
    let mut snapshot = ProviderSnapshot::from_config(&account);
    snapshot.apply_usage(
        &super::KeyUsage {
            has_limit: true,
            limit_usd: 1000.0,
            has_limit_remaining: true,
            limit_remaining_usd: 750.0,
            effective_budget: Some(super::KeyBudget {
                scope: "member".to_owned(),
                limit_usd: 1000.0,
                spend_usd: 250.0,
                remaining_usd: 750.0,
                reset_interval: "monthly".to_owned(),
                include_byok: true,
            }),
            budgets: vec![super::KeyBudget {
                scope: "member".to_owned(),
                limit_usd: 1000.0,
                spend_usd: 250.0,
                remaining_usd: 750.0,
                reset_interval: "monthly".to_owned(),
                include_byok: true,
            }],
            ..super::KeyUsage::default()
        },
        100,
    );
    snapshot.apply_analytics(&super::analytics::Report {
        state: "ok".to_owned(),
        source: "openrouter-analytics".to_owned(),
        window_days: 30,
        models: vec![super::analytics::ModelUsage {
            model: "openai/gpt-5".to_owned(),
            provider: "openai".to_owned(),
            requests: 10,
            total_tokens: 2000,
            cost_usd: 1.5,
            ..super::analytics::ModelUsage::default()
        }],
        error: String::new(),
    });
    snapshot
}

pub(super) fn provider_row(object: &ProviderSnapshot, property: &str) -> String {
    let object = ProviderObject {
        id: object.id.clone(),
        snapshot: object.clone(),
    };
    match property {
        "Budgets" => format!("{:?}", super::budget_rows(&object.snapshot)),
        "EffectiveBudget" => format!("{:?}", super::effective_budget_row(&object.snapshot)),
        "ModelUsage" => format!("{:?}", super::model_usage_rows(&object.snapshot)),
        _ => String::new(),
    }
}
