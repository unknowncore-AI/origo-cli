use aros_protocol::ModelProviderCatalog;

pub fn model_provider_profiles() -> crate::Result<ModelProviderCatalog> {
    Ok(serde_json::from_str(include_str!(
        "model/provider_profiles.json"
    ))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ark_subscription_routes_are_separate_from_pay_as_you_go() {
        let catalog = model_provider_profiles().unwrap();
        for (id, base_url, catalog_support) in [
            (
                "doubao",
                "https://ark.cn-beijing.volces.com/api/v3",
                "unknown",
            ),
            (
                "doubao-agent-plan",
                "https://ark.cn-beijing.volces.com/api/plan/v3",
                "unavailable",
            ),
            (
                "doubao-coding-plan",
                "https://ark.cn-beijing.volces.com/api/coding/v3",
                "unknown",
            ),
        ] {
            let matches: Vec<_> = catalog
                .profiles
                .iter()
                .filter(|profile| profile.id == id)
                .collect();
            assert_eq!(matches.len(), 1, "{id}");
            let profile = matches[0];
            assert_eq!(profile.base_url.as_deref(), Some(base_url), "{id}");
            assert_eq!(profile.protocol, "openai_compatible", "{id}");
            assert!(profile.key_required, "{id}");
            assert_eq!(profile.catalog_support, catalog_support, "{id}");
        }
    }
}
