use cass_connectors::connectors::codex::path_policy::ScanExclusions;
use cass_connectors::connectors::source_dependencies::{
    SourceDependencyPolicy, source_dependency_policy,
};
use cass_connectors::connectors::{
    NormalizedConversation, get_connector_factories, get_connector_registrations,
};
use cass_connectors::source_onboarding::conv_map::map_to_internal;
use cass_connectors::sources::config::SourcesConfig;

#[test]
fn public_connector_sources_and_onboarding_facade_is_nameable() {
    let factories = get_connector_factories();
    assert!(!factories.is_empty());
    for (_, factory) in factories {
        let _connector = factory();
    }

    let registrations = get_connector_registrations();
    assert!(
        registrations
            .iter()
            .any(|registration| registration.name == "codex")
    );
    assert!(
        registrations
            .iter()
            .any(|registration| registration.name == "claude")
    );
    assert_eq!(
        source_dependency_policy("definitely-unknown-source"),
        SourceDependencyPolicy::ObserveParentDirectory
    );

    ScanExclusions::from_env().validate().unwrap();

    let config = SourcesConfig::default();
    config.validate().unwrap();

    let conversation = NormalizedConversation {
        agent_slug: "codex".to_string(),
        external_id: Some("public-facade".to_string()),
        title: Some("public facade".to_string()),
        workspace: None,
        source_path: std::path::PathBuf::from("rollout-log.jsonl"),
        started_at: None,
        ended_at: None,
        metadata: serde_json::Value::Null,
        messages: Vec::new(),
    };
    let mapped = map_to_internal(&conversation);
    assert_eq!(mapped.agent_slug, "codex");
    assert!(mapped.messages.is_empty());
}
