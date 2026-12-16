use super::test::{contract_provider_snapshot, provider_row};

#[test]
fn published_provider_rows_share_one_budget_source() {
    let snapshot = contract_provider_snapshot();
    let budgets = provider_row(&snapshot, "Budgets");
    let budget = provider_row(&snapshot, "EffectiveBudget");
    assert!(!budgets.is_empty());
    assert!(!budget.is_empty());
    assert!(budget.contains("member"));
    let serialized = format!("{budgets} {budget}");
    assert!(!serialized.contains("sk-"));
    assert!(!serialized.contains("/home/"));
}

#[test]
fn model_rows_come_from_analytics_without_local_paths() {
    let snapshot = contract_provider_snapshot();
    let models = provider_row(&snapshot, "ModelUsage");
    assert!(models.contains("openai/gpt-5"));
    assert!(models.contains("1.5"));
    let serialized = format!("{models}");
    assert!(!serialized.contains("sk-"));
    assert!(!serialized.contains("/home/"));
    assert_eq!(snapshot.model_usage_source, "openrouter-analytics");
    assert_eq!(snapshot.model_usage_state, "ok");
}
