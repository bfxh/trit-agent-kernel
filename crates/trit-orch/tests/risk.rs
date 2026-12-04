use trit_orch::{Error, RiskKey, RiskModel, RiskPrior, RiskSignal};

#[test]
fn samples_below_floor_are_unknown_not_zero_or_half() {
    let mut model = RiskModel::new(8).unwrap();
    let key = RiskKey::new("bash:rm");
    assert_eq!(model.samples(&key), 0);
    assert!(model.p_safe_bp(&key).is_none());
    let signal = model.signal(&key);
    assert!(signal.is_unknown());
    assert_eq!(signal.p_safe_bp, None);
    assert_eq!(signal.samples, 0);
    assert_eq!(signal.min_samples, 8);
    assert_eq!(signal.at_least_bp(9_000), None);

    for _ in 0..7 {
        model.record(&key, true);
    }
    assert!(model.signal(&key).is_unknown(), "7 个样本仍低于下限");
    model.record(&key, true);
    let signal = model.signal(&key);
    assert!(!signal.is_unknown());
    assert_eq!(signal.p_safe_bp, Some(9_000), "Beta(1,1) + 8 safe = 9/10");
}

#[test]
fn mixed_observations_are_beta_smoothed() {
    let mut model = RiskModel::new(8).unwrap();
    let key = RiskKey::new("write:out");
    for _ in 0..7 {
        model.record(&key, true);
    }
    model.record(&key, false);
    let signal = model.signal(&key);
    assert_eq!(
        signal.p_safe_bp,
        Some(8_000),
        "7 safe + 1 unsafe + Beta(1,1)"
    );
    assert_eq!(signal.at_least_bp(8_000), Some(true));
    assert_eq!(signal.at_least_bp(8_500), Some(false));
}

#[test]
fn zero_sample_floor_is_rejected() {
    let error = RiskModel::new(0).unwrap_err();
    assert_eq!(error.kind(), "risk_min_samples_zero");
    assert_eq!(error, Error::RiskMinSamplesZero);
}

#[test]
fn custom_prior_changes_the_smoothed_probability() {
    let mut model = RiskModel::new(2).unwrap().with_prior(RiskPrior::new(5, 1));
    let key = RiskKey::new("deploy");
    model.record(&key, true);
    model.record(&key, true);
    let signal = model.signal(&key);
    assert_eq!(signal.p_safe_bp, Some(8_750), "(2 + 5) / (2 + 6)");
    assert_eq!(model.safe(&key), 2);
}

#[test]
fn action_keys_are_stable_and_do_not_leak_commands() {
    let first = RiskKey::for_action("bash", Some("rm -rf /tmp/x"));
    let same = RiskKey::for_action("bash", Some("rm -rf /tmp/x"));
    let other = RiskKey::for_action("bash", Some("cargo test"));
    assert_eq!(first, same);
    assert_ne!(first, other);
    assert!(first.as_str().starts_with("sha256:"));
    assert!(!first.as_str().contains("rm -rf"));
}

#[test]
fn signal_and_model_round_trip_through_json() {
    let mut model = RiskModel::new(2).unwrap();
    let key = RiskKey::new("read:src");
    model.record(&key, true);
    model.record(&key, false);
    let signal = model.signal(&key);
    let json = serde_json::to_string(&signal).unwrap();
    let decoded: RiskSignal = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, signal);

    let model_json = serde_json::to_string(&model).unwrap();
    let decoded: RiskModel = serde_json::from_str(&model_json).unwrap();
    assert_eq!(decoded, model);
}

#[test]
fn from_observations_accumulates_duplicate_keys() {
    let key = RiskKey::new("read:src");
    let model = RiskModel::from_observations(
        2,
        vec![
            (key.clone(), true),
            (key.clone(), false),
            (key.clone(), true),
        ],
    )
    .unwrap();
    assert_eq!(model.samples(&key), 3);
    assert_eq!(model.safe(&key), 2);
    assert_eq!(model.signal(&key).p_safe_bp, Some(6_000), "(2+1)/(3+2)");
}
