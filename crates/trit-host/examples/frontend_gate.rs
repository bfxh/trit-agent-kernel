//! 前端交接包的可执行入口：输出内核能力矩阵，或按前端上报生成 GateReport。
//!
//! 用法：
//!   cargo run -p trit-host --example frontend_gate -- --matrix
//!   cargo run -p trit-host --example frontend_gate -- \
//!       --capabilities docs/fixtures/frontend/capabilities.json \
//!       --request docs/fixtures/frontend/gate-request.json
//!
//! 输出是稳定 JSON；前端可用它生成自己的能力表，或在 CI 里对拍 golden。

use std::process::ExitCode;

use serde::de::DeserializeOwned;
use trit_host::{FeatureGate, FrontendCapabilities, GateRequest};

fn usage() -> ExitCode {
    eprintln!(
        "usage: frontend_gate [--matrix] [--capabilities <json>] [--request <json>]\n\
         \n\
         --matrix            只输出能力矩阵（默认）\n\
         --capabilities      前端自报的 api_level / features\n\
         --request           enable / disable 请求\n\
         \n\
         同时给 --capabilities 与 --request 时输出 GateReport。"
    );
    ExitCode::from(2)
}

fn read_json<T: DeserializeOwned>(path: &str) -> Result<T, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {path}: {error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("invalid json in {path}: {error}"))
}

fn matrix(gate: &FeatureGate) -> serde_json::Value {
    let features: Vec<_> = gate
        .specs()
        .map(|spec| serde_json::to_value(spec).expect("FeatureSpec serializes"))
        .collect();
    let groups: Vec<_> = gate
        .groups()
        .iter()
        .map(|group| serde_json::to_value(group).expect("FeatureGroupSpec serializes"))
        .collect();
    serde_json::json!({
        "schema": "trit.frontend-matrix/v1",
        "features": features,
        "groups": groups,
    })
}

fn main() -> ExitCode {
    let mut matrix_only = false;
    let mut capabilities_path: Option<String> = None;
    let mut request_path: Option<String> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--matrix" => matrix_only = true,
            "--capabilities" => match args.next() {
                Some(path) => capabilities_path = Some(path),
                None => return usage(),
            },
            "--request" => match args.next() {
                Some(path) => request_path = Some(path),
                None => return usage(),
            },
            "--help" | "-h" => return usage(),
            other => {
                eprintln!("unknown argument: {other}");
                return usage();
            }
        }
    }

    let gate = FeatureGate::kernel_defaults();
    if matrix_only || (capabilities_path.is_none() && request_path.is_none()) {
        match serde_json::to_string_pretty(&matrix(&gate)) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("cannot encode matrix: {error}");
                return ExitCode::from(1);
            }
        }
        return ExitCode::SUCCESS;
    }

    let frontend: FrontendCapabilities = match capabilities_path {
        Some(path) => match read_json(&path) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::from(2);
            }
        },
        None => FrontendCapabilities::default(),
    };
    let request: GateRequest = match request_path {
        Some(path) => match read_json(&path) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::from(2);
            }
        },
        None => GateRequest::default(),
    };

    let report = gate.resolve(&frontend, &request);
    match serde_json::to_string_pretty(&report) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("cannot encode report: {error}");
            ExitCode::from(1)
        }
    }
}
