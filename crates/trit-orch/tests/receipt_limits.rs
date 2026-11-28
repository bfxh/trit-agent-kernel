//! 交接包/回执表的上限：字段、列表与条目数都必须有界。

use trit_orch::{HandoffPacket, ReceiptLedger};

fn packet() -> HandoffPacket {
    HandoffPacket {
        id: "h1".into(),
        from: "alice".into(),
        to: "bob".into(),
        goal: "ship".into(),
        base_commit: "abc".into(),
        state_hash: "sha256:abc".into(),
        decisions: Vec::new(),
        open_questions: Vec::new(),
        claims: Vec::new(),
        evidence: Vec::new(),
        next_action: "run gates".into(),
        idempotency_key: "handoff:h1".into(),
        expires_at: 100,
    }
}

#[test]
fn oversized_handoff_field_is_rejected() {
    let mut packet = packet();
    packet.goal = "x".repeat(4097);
    let error = packet.validate(1).unwrap_err();
    assert!(error.to_string().contains("too long"), "{error}");
}

#[test]
fn oversized_handoff_list_is_rejected() {
    let mut packet = packet();
    packet.claims = vec!["claim".into(); 257];
    let error = packet.validate(1).unwrap_err();
    assert!(error.to_string().contains("too long"), "{error}");
}

#[test]
fn receipt_ledger_has_a_capacity_limit() {
    let mut ledger = ReceiptLedger::new();
    for index in 0..4096 {
        ledger
            .record(&format!("r{index}"), &format!("k{index}"))
            .unwrap();
    }
    let error = ledger.record("overflow", "overflow").unwrap_err();
    assert!(error.to_string().contains("4096"), "{error}");
}
