//! AWS SigV4 签名与 UTC 时间格式化。
//!
//! 只为 Bedrock Converse 实现所需子集：固定 method POST、无 query 规范化、
//! 固定 header 集。签名算法按 AWS 文档逐条实现，用 ring 的 HMAC-SHA256 / SHA256，
//! 不自己写哈希。

use ring::digest::{SHA256, digest};
use ring::hmac;

use crate::AgentError;

/// 十六进制小写编码。
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex(digest(&SHA256, bytes).as_ref())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::sign(&key, data).as_ref().to_vec()
}

/// UTC 时间 → (`YYYYMMDDTHHMMSSZ`, `YYYYMMDD`)，SigV4 的两个日期字段。
pub(crate) fn aws_timestamps(now: std::time::SystemTime) -> (String, String) {
    let secs = now
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let (year, month, day, hour, minute, second) = civil_from_unix(secs);
    (
        format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z"),
        format!("{year:04}{month:02}{day:02}"),
    )
}

/// Howard Hinnant 的 days-from-civil 逆算法；不引第三方日期库。
fn civil_from_unix(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    const SECS_PER_DAY: u64 = 86_400;
    let days = (secs / SECS_PER_DAY) as i64;
    let rem = secs % SECS_PER_DAY;
    let hour = (rem / 3600) as u32;
    let minute = ((rem % 3600) / 60) as u32;
    let second = (rem % 60) as u32;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (
        if month <= 2 { year + 1 } else { year },
        month,
        day,
        hour,
        minute,
        second,
    )
}

/// `https://host/path?query` → (`host`, `path`)。query 不参与签名。
fn host_and_path(url: &str) -> Result<(String, String), AgentError> {
    let rest = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .ok_or_else(|| AgentError::Provider(format!("sigv4: url needs a scheme: {url}")))?;
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, "/".to_owned()),
    };
    let host = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    let host = host
        .split_once(':')
        .map(|(host, _)| host)
        .unwrap_or(host)
        .to_ascii_lowercase();
    let path = path.split_once('?').map(|(path, _)| path).unwrap_or(&path);
    Ok((host, path.to_owned()))
}

pub(crate) struct SigV4Request<'a> {
    pub access_key: &'a str,
    pub secret_key: &'a str,
    pub session_token: Option<&'a str>,
    pub region: &'a str,
    pub service: &'a str,
    /// `POST` / `GET` 等，canonical request 的首行。
    pub method: &'a str,
    /// `YYYYMMDDTHHMMSSZ`
    pub timestamp: &'a str,
    pub url: &'a str,
    pub body: &'a [u8],
}

/// 生成 `Authorization: AWS4-HMAC-SHA256 ...` 的值，并返回签名所需的
/// `x-amz-date` / `x-amz-content-sha256` / 可选 session token 头。
pub(crate) fn sigv4_authorization(
    request: &SigV4Request<'_>,
) -> Result<Vec<(String, String)>, AgentError> {
    let (host, path) = host_and_path(request.url)?;
    let date = request
        .timestamp
        .split_once('T')
        .map(|(date, _)| date)
        .ok_or_else(|| AgentError::Provider("sigv4: bad timestamp".into()))?;
    let payload_hash = sha256_hex(request.body);

    let mut headers = vec![
        ("content-type".to_owned(), "application/json".to_owned()),
        ("host".to_owned(), host),
        ("x-amz-content-sha256".to_owned(), payload_hash.clone()),
        ("x-amz-date".to_owned(), request.timestamp.to_owned()),
    ];
    if let Some(token) = request.session_token {
        headers.push(("x-amz-security-token".to_owned(), token.to_owned()));
    }
    headers.sort();

    let canonical_headers: String = headers
        .iter()
        .map(|(name, value)| format!("{name}:{value}\n"))
        .collect();
    let signed_headers = headers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_request = format!(
        "{}\n{path}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
        request.method
    );

    let scope = format!("{date}/{}/{}/aws4_request", request.region, request.service);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{scope}\n{}",
        request.timestamp,
        sha256_hex(canonical_request.as_bytes())
    );

    let mut key = hmac_sha256(
        request.secret_key.as_bytes(),
        format!("AWS4{date}").as_bytes(),
    );
    key = hmac_sha256(&key, request.region.as_bytes());
    key = hmac_sha256(&key, request.service.as_bytes());
    key = hmac_sha256(&key, b"aws4_request");
    let signature = hex(&hmac_sha256(&key, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        request.access_key
    );
    let mut out = vec![
        ("Authorization".to_owned(), authorization),
        ("x-amz-content-sha256".to_owned(), payload_hash),
        ("x-amz-date".to_owned(), request.timestamp.to_owned()),
    ];
    if let Some(token) = request.session_token {
        out.push(("x-amz-security-token".to_owned(), token.to_owned()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_convert_known_epochs() {
        // 2024-01-01T00:00:00Z 与 2026-12-31T00:00:00Z
        let (stamp, date) =
            aws_timestamps(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_704_067_200));
        assert_eq!(stamp, "20240101T000000Z");
        assert_eq!(date, "20240101");
        let (stamp, date) =
            aws_timestamps(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_798_675_200));
        assert_eq!(stamp, "20261231T000000Z");
        assert_eq!(date, "20261231");
    }

    #[test]
    fn canonical_request_and_authorization_have_expected_shape() {
        let headers = sigv4_authorization(&SigV4Request {
            access_key: "AKIDEXAMPLE",
            secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            session_token: None,
            region: "us-east-1",
            service: "bedrock",
            method: "POST",
            timestamp: "20240101T000000Z",
            url: "https://bedrock-runtime.us-east-1.amazonaws.com/model/x/converse",
            body: b"{\"messages\":[]}",
        })
        .unwrap();
        let authorization = &headers[0].1;
        assert!(
            authorization.starts_with(
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20240101/us-east-1/bedrock/aws4_request"
            ),
            "{authorization}"
        );
        assert!(
            authorization
                .contains("SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date"),
            "{authorization}"
        );
        let signature = authorization
            .rsplit_once("Signature=")
            .map(|(_, signature)| signature)
            .unwrap();
        assert_eq!(signature.len(), 64, "{signature}");
        assert!(signature.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(headers[1].1, sha256_hex(b"{\"messages\":[]}"));
    }

    #[test]
    fn signature_is_stable_and_body_sensitive() {
        let first = sigv4_authorization(&SigV4Request {
            access_key: "AK",
            secret_key: "SK",
            session_token: None,
            region: "us-east-1",
            service: "bedrock",
            method: "POST",
            timestamp: "20240101T000000Z",
            url: "https://bedrock-runtime.us-east-1.amazonaws.com/model/x/converse",
            body: b"{\"a\":1}",
        })
        .unwrap();
        let second = sigv4_authorization(&SigV4Request {
            access_key: "AK",
            secret_key: "SK",
            session_token: None,
            region: "us-east-1",
            service: "bedrock",
            method: "POST",
            timestamp: "20240101T000000Z",
            url: "https://bedrock-runtime.us-east-1.amazonaws.com/model/x/converse",
            body: b"{\"a\":1}",
        })
        .unwrap();
        assert_eq!(first[0].1, second[0].1);

        let changed = sigv4_authorization(&SigV4Request {
            access_key: "AK",
            secret_key: "SK",
            session_token: None,
            region: "us-east-1",
            service: "bedrock",
            method: "POST",
            timestamp: "20240101T000000Z",
            url: "https://bedrock-runtime.us-east-1.amazonaws.com/model/x/converse",
            body: b"{\"a\":2}",
        })
        .unwrap();
        assert_ne!(first[0].1, changed[0].1);
    }

    #[test]
    fn session_token_joins_signed_headers() {
        let headers = sigv4_authorization(&SigV4Request {
            access_key: "AK",
            secret_key: "SK",
            session_token: Some("session-token"),
            region: "us-east-1",
            service: "bedrock",
            method: "POST",
            timestamp: "20240101T000000Z",
            url: "https://bedrock-runtime.us-east-1.amazonaws.com/model/x/converse",
            body: b"{}",
        })
        .unwrap();
        assert!(
            headers[0].1.contains("x-amz-security-token"),
            "{}",
            headers[0].1
        );
    }

    #[test]
    fn host_and_path_strips_scheme_port_and_query() {
        let (host, path) = host_and_path(
            "https://Bedrock-Runtime.us-east-1.amazonaws.com:443/model/x/converse?a=1",
        )
        .unwrap();
        assert_eq!(host, "bedrock-runtime.us-east-1.amazonaws.com");
        assert_eq!(path, "/model/x/converse");
    }
}
