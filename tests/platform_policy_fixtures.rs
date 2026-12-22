use noveum_ai_gateway::policy::decision::Phase;
use noveum_ai_gateway::policy::engine::EngineOptions;
use noveum_ai_gateway::policy::platform::translate_bundle;
use noveum_ai_gateway::policy::PolicyEngine;
use serde_json::{json, Value};

const PLATFORM_POLICIES: &str = include_str!("fixtures/platform_policies.json");

fn fixture_group(group: &str) -> Vec<Value> {
    let fixtures: Value = serde_json::from_str(PLATFORM_POLICIES).unwrap();
    fixtures[group].as_array().unwrap().clone()
}

fn compile_fixture(policy: &Value) -> PolicyEngine {
    let bundle = translate_bundle(&json!({ "policies": [policy] })).unwrap();
    PolicyEngine::from_bundle(&bundle, EngineOptions::default())
}

fn assert_compiles(policy: &Value) {
    let engine = compile_fixture(policy);
    assert_eq!(engine.rejected_policies(), Vec::<String>::new());
    assert_eq!(engine.active_policy_count(), 1, "{}", policy["name"]);
}

#[test]
fn accepted_platform_policies_compile() {
    for case in fixture_group("accepted") {
        assert_compiles(&case["policy"]);
    }
}

#[test]
fn engine_only_platform_policies_compile() {
    for policy in fixture_group("engine_only") {
        assert_compiles(&policy);
    }
}

#[test]
fn refused_platform_policies_are_rejected() {
    for policy in fixture_group("refused") {
        let engine = compile_fixture(&policy);
        let rejected = engine.rejected_policies();
        assert_eq!(rejected.len(), 1, "{}", policy["name"]);
        assert!(rejected[0].contains("invalid config"), "{rejected:?}");
    }
}

#[test]
fn every_content_rule_enforces_on_its_sample() {
    let mut enforced = std::collections::BTreeSet::new();
    for case in fixture_group("accepted") {
        let Some(sample) = case.get("sample") else {
            continue;
        };
        let name = &case["policy"]["name"];
        let engine = compile_fixture(&case["policy"]);
        let phase = match sample["phase"].as_str().unwrap() {
            "input" => Phase::Input,
            "output" => Phase::Output,
            other => panic!("unexpected sample phase {other}"),
        };
        let blocks = |payload: &Value| {
            let model = payload["model"].as_str().unwrap();
            let text = payload["text"].as_str().unwrap();
            engine
                .evaluate(phase, model, text, None, None, None)
                .is_blocked()
        };
        assert!(blocks(&sample["blocked"]), "{name} missed its sample");
        assert!(!blocks(&sample["allowed"]), "{name} matched clean text");
        enforced.insert(case["policy"]["type"].as_str().unwrap().to_string());
    }
    assert_eq!(
        enforced.into_iter().collect::<Vec<_>>(),
        [
            "BANNED_SUBSTRINGS",
            "JSON_SCHEMA",
            "MODEL_ALLOWLIST",
            "PII_DETECTION",
            "REGEX_MATCH",
            "SECRETS_DETECTION",
            "TOKEN_LENGTH_CAP",
        ]
    );
}
