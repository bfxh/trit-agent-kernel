//! 认领闸门对共享表的自检：Rust `ClaimStore::gate` 逐条跑
//! `tests/fixtures/claim_gate_cases.json`。
//!
//! 这张表在本仓**只有这一个消费者**：`scripts/agent_claims.py` 不在本仓，Python 侧的
//! 判据由它自己的仓负责。文件名里的 "parity" 是历史遗留——它对的是「表 vs Rust 实现」，
//! 不是「Rust vs Python 两侧都跑过」。别拿它当两侧对齐的证据。
//!
//! 改口径必须同时改表和 `trit-orch` 实现，只改一边就在这里判红。表内容用 FNV-1a 64
//! 钉死：改表必须同步改 `FIXTURE_FNV1A64`，否则判红。

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use trit_core::Ternary;
use trit_orch::{Claim, ClaimStore};

const FIXTURE: &str = include_str!("fixtures/claim_gate_cases.json");
/// 共享表正文的 FNV-1a 64 摘要；改表内容必须同步改这里。
const FIXTURE_FNV1A64: u64 = 0x3143_932b_7156_7665;

#[derive(Deserialize)]
struct Doc {
    spec: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    claims: Vec<RawClaim>,
    query: Query,
    expect: String,
    why: String,
}

#[derive(Deserialize)]
struct RawClaim {
    id: String,
    owner: String,
    paths: Vec<String>,
    acquired_at: u64,
    expires_at: u64,
}

#[derive(Deserialize)]
struct Query {
    owner: String,
    paths: Vec<String>,
    now: u64,
}

fn ternary(label: &str) -> Ternary {
    match label {
        "true" => Ternary::True,
        "false" => Ternary::False,
        "unknown" => Ternary::Unknown,
        other => panic!("表里的 expect 不是三态之一：{other}"),
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn store_of(case: &Case) -> ClaimStore {
    let claims = case
        .claims
        .iter()
        .map(|raw| Claim {
            id: raw.id.clone(),
            owner: raw.owner.clone(),
            paths: raw.paths.clone(),
            intent: String::new(),
            fencing: 0,
            acquired_at: raw.acquired_at,
            expires_at: raw.expires_at,
        })
        .collect();
    ClaimStore::from_claims(claims, 0)
        .unwrap_or_else(|err| panic!("{} 的声明表建不起来：{err}", case.name))
}

/// 表被改过就必须有人复核：摘要对不上直接判红。
#[test]
fn fixture_matches_pinned_digest() {
    let digest = fnv1a64(FIXTURE.as_bytes());
    assert_eq!(
        digest, FIXTURE_FNV1A64,
        "共享表内容变了（实到 {digest:016x}）：确认口径改动后同步改 FIXTURE_FNV1A64"
    );
}

/// 共享表逐条对账（只对 Rust 侧）。
#[test]
fn claim_gate_matches_shared_table() {
    let doc: Doc = serde_json::from_str(FIXTURE).expect("共享表必须能解析");
    assert_eq!(
        doc.spec, "bfxh/trit claim-gate parity v1",
        "表版本变了要同步改实现"
    );
    assert!(
        doc.cases.len() >= 12,
        "共享表只剩 {} 条，门在空转",
        doc.cases.len()
    );

    let mut mismatches = Vec::new();
    for case in &doc.cases {
        let want = ternary(&case.expect);
        let got = store_of(case)
            .gate(&case.query.paths, &case.query.owner, case.query.now)
            .unwrap_or_else(|err| panic!("{}：gate 直接报错 {err}", case.name));
        if got != want {
            mismatches.push(format!("{}：期望 {want:?}，实到 {got:?}", case.name));
        }
    }
    assert!(
        mismatches.is_empty(),
        "gate 与共享表不一致：\n{}",
        mismatches.join("\n")
    );
}

/// 表本身要站得住：三种答案各至少三条、名字唯一、每条都写清它在钉什么。
#[test]
fn shared_table_is_a_real_contract() {
    let doc: Doc = serde_json::from_str(FIXTURE).expect("共享表必须能解析");
    let mut tally: BTreeMap<String, usize> = BTreeMap::new();
    let mut names = BTreeSet::new();
    for case in &doc.cases {
        *tally.entry(case.expect.clone()).or_default() += 1;
        assert!(
            names.insert(case.name.clone()),
            "用例名 {} 重复：报错时点不准是哪一条",
            case.name
        );
        assert!(
            !case.why.trim().is_empty(),
            "用例 {} 没写清它在钉什么",
            case.name
        );
    }
    for verdict in ["true", "false", "unknown"] {
        let count = tally.get(verdict).copied().unwrap_or_default();
        assert!(
            count >= 3,
            "共享表里 {verdict} 只有 {count} 条：这一态的判据太薄"
        );
    }
}
