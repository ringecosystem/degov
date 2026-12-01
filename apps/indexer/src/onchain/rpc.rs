use reqwest::{Client, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;

use crate::ChainReadFailureKind;

const MAX_RPC_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_RPC_HTTP_ERROR_BYTES: usize = 64 * 1024;
const MAX_ERROR_DEPTH: usize = 8;
const MAX_ERROR_NODES: usize = 48;
const MAX_ERROR_MESSAGE_BYTES: usize = 1024;

#[derive(Debug, Error)]
pub(super) enum RpcError {
    #[error("RPC request timed out")]
    Timeout {
        status: Option<StatusCode>,
        #[source]
        source: reqwest::Error,
    },
    #[error("RPC transport error sending request")]
    Transport {
        status: Option<StatusCode>,
        #[source]
        source: reqwest::Error,
    },
    #[error("RPC failed with HTTP {status}")]
    Http {
        status: StatusCode,
        error: Option<Box<JsonRpcError>>,
    },
    #[error("RPC response could not be decoded: {0}")]
    Decode(&'static str),
    #[error("RPC worker failed")]
    Worker,
    #[cfg(test)]
    #[error("{0}")]
    Mock(String),
}

#[derive(Debug)]
pub(super) struct JsonRpcError {
    code: Option<Value>,
    message: Option<String>,
    data: Option<Value>,
    evidence: ErrorEvidence,
}

#[derive(Clone, Copy, Debug, Default)]
struct ErrorEvidence {
    reverted: bool,
    uncertain: bool,
    diagnostic: Option<&'static str>,
}

impl RpcError {
    fn request(status: Option<StatusCode>, source: reqwest::Error) -> Self {
        let source = source.without_url();
        if source.is_timeout() {
            Self::Timeout { status, source }
        } else {
            Self::Transport { status, source }
        }
    }

    pub(super) fn kind(&self, is_eth_call: bool) -> ChainReadFailureKind {
        match self {
            Self::Http {
                status,
                error: Some(error),
            } if is_eth_call
                && (status.is_success()
                    || *status == StatusCode::BAD_REQUEST
                    || *status == StatusCode::UNPROCESSABLE_ENTITY)
                && error.evidence.reverted
                && !error.evidence.uncertain =>
            {
                ChainReadFailureKind::Reverted
            }
            Self::Decode(_) => ChainReadFailureKind::Decode,
            Self::Worker => ChainReadFailureKind::Internal,
            #[cfg(test)]
            Self::Mock(message) if is_eth_call && explicit_revert(message) => {
                ChainReadFailureKind::Reverted
            }
            _ => ChainReadFailureKind::Transport,
        }
    }

    pub(super) fn historical_state_unavailable(&self) -> bool {
        let message = match self {
            Self::Http {
                status,
                error: Some(error),
            } if status.is_success() => error.message.as_deref(),
            #[cfg(test)]
            Self::Mock(message) => Some(message.as_str()),
            _ => None,
        };
        message.is_some_and(|message| {
            let message = message.to_ascii_lowercase();
            (message.contains("historical state") && message.contains("not available"))
                || message.contains("endpoint missing data")
                || message.contains("remote endpoint does not have this data")
        })
    }

    // Only allowlisted diagnostics leave this boundary. Provider messages and data
    // can contain upstream credentials, request details, or arbitrary revert text.
    pub(super) fn diagnostic(&self, kind: ChainReadFailureKind) -> String {
        match self {
            Self::Http {
                status,
                error: Some(error),
            } => {
                let detail = if kind == ChainReadFailureKind::Reverted {
                    Some("execution reverted")
                } else if status.is_success() {
                    error.evidence.diagnostic
                } else {
                    None
                };
                let code = error
                    .code
                    .as_ref()
                    .and_then(Value::as_i64)
                    .map(|code| format!(" code={code}"))
                    .unwrap_or_default();
                let has_message = error.message.is_some();
                let has_data = error.data.is_some();
                format!(
                    "RPC error (HTTP {status}{code} message_present={has_message} data_present={has_data}){}",
                    detail
                        .map(|detail| format!(": {detail}"))
                        .unwrap_or_default()
                )
            }
            Self::Transport {
                status: Some(status),
                ..
            }
            | Self::Timeout {
                status: Some(status),
                ..
            } => format!("{self} (HTTP {status})"),
            _ => self.to_string(),
        }
    }
}

pub(super) async fn request<T: DeserializeOwned>(
    client: &Client,
    url: &str,
    body: Value,
) -> Result<T, RpcError> {
    let mut response = client
        .post(url)
        .json(&body)
        .send()
        .await
        .map_err(|error| RpcError::request(None, error))?;
    let status = response.status();
    let limit = if status.is_success() {
        MAX_RPC_RESPONSE_BYTES
    } else {
        MAX_RPC_HTTP_ERROR_BYTES
    };
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| RpcError::request(Some(status), error))?
    {
        if chunk.len() > limit - body.len() {
            return if status.is_success() {
                Err(RpcError::Decode("response exceeds size limit"))
            } else {
                Err(RpcError::Http {
                    status,
                    error: None,
                })
            };
        }
        body.extend_from_slice(&chunk);
    }
    parse_response(status, &body)
}

fn parse_response<T: DeserializeOwned>(status: StatusCode, body: &[u8]) -> Result<T, RpcError> {
    let payload = serde_json::from_slice::<Value>(body);
    let error = payload
        .as_ref()
        .ok()
        .and_then(|payload| payload.get("error"))
        .filter(|error| !error.is_null())
        .map(JsonRpcError::from_payload);
    if !status.is_success() || error.is_some() {
        return Err(RpcError::Http {
            status,
            error: error.map(Box::new),
        });
    }
    let mut payload = payload.map_err(|_| RpcError::Decode("invalid JSON"))?;
    let result = payload
        .get_mut("result")
        .map(Value::take)
        .unwrap_or_default();
    serde_json::from_value(result).map_err(|_| RpcError::Decode("missing or invalid result"))
}

impl JsonRpcError {
    fn from_payload(payload: &Value) -> Self {
        let mut budget = MAX_ERROR_NODES;
        let mut evidence = ErrorEvidence::default();
        inspect_transient(payload, RevertPath::Error, 0, &mut budget, &mut evidence);
        evidence.reverted = !evidence.uncertain && has_confirmed_revert(payload);
        Self {
            code: payload.get("code").cloned(),
            message: payload
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned),
            data: payload.get("data").cloned(),
            evidence,
        }
    }
}

#[derive(Clone, Copy)]
enum RevertPath {
    Error,
    Details,
    DataWrapper,
    Reason,
    Unrecognized,
}

impl RevertPath {
    fn child(self, key: &str, value: &Value) -> Self {
        match (self, key) {
            (Self::Error | Self::Details | Self::DataWrapper, "error" | "cause") => Self::Error,
            (Self::Error, "details") => Self::Details,
            (Self::Error, "data") if value["code"] == "ErrEndpointExecutionException" => {
                Self::Error
            }
            (Self::Error, "data")
                if value.get("error").is_some() || value.get("cause").is_some() =>
            {
                Self::DataWrapper
            }
            _ => Self::Unrecognized,
        }
    }

    fn revert_fields(self) -> (&'static [&'static str], &'static str) {
        match self {
            Self::Error => (&["code"], "message"),
            Self::Details => (&["normalizedCode", "originalCode"], "originalMessage"),
            _ => (&[], ""),
        }
    }

    fn confirmed_message_field(self, value: &Value) -> Option<&'static str> {
        let (codes, message) = self.revert_fields();
        codes
            .iter()
            .any(|code| confirms_revert_code(value, code, message))
            .then_some(message)
    }
}

fn inspect_transient(
    value: &Value,
    path: RevertPath,
    depth: usize,
    budget: &mut usize,
    evidence: &mut ErrorEvidence,
) {
    if depth >= MAX_ERROR_DEPTH || *budget == 0 {
        evidence.uncertain = true;
        return;
    }
    *budget -= 1;

    match value {
        Value::Object(object) => {
            let (revert_codes, revert_message_field) = path.revert_fields();
            let confirmed_message_field = path.confirmed_message_field(value);
            for (key, child) in object {
                // A gateway envelope can wrap a downstream execution error.
                // All embedded numeric codes must agree with the revert.
                let check_code = match key.as_str() {
                    "code" => depth > 0 || child.as_i64() == Some(-32000),
                    "normalizedCode" | "originalCode" => true,
                    _ => false,
                };
                let message_field = if revert_codes.contains(&key.as_str()) {
                    revert_message_field
                } else if key == "originalCode" {
                    "originalMessage"
                } else {
                    "message"
                };
                if child.is_number()
                    && check_code
                    && !confirms_revert_code(value, key, message_field)
                {
                    evidence.uncertain = true;
                }
                let code = child.as_i64().or_else(|| child.as_str()?.parse().ok());
                let transport_status = matches!(code, Some(401 | 403 | 429 | 500..=599));
                evidence.uncertain |= match key.as_str() {
                    "status" | "statusCode" | "httpStatus" => transport_status,
                    "code" | "normalizedCode" | "originalCode" => {
                        transport_status
                            || matches!(code, Some(-32602..=-32600 | -32005 | -32002 | -32001))
                            || child.as_str().is_some_and(|code| {
                                code.starts_with("ErrUpstreams")
                                    || matches!(
                                        code,
                                        "ErrEndpointMissingData"
                                            | "ErrEndpointCapacityExceeded"
                                            | "ErrEndpointRequestTimeout"
                                            | "ErrEndpointServerSideException"
                                            | "ErrEndpointUnauthorized"
                                            | "ErrEndpointUnsupported"
                                    )
                            })
                    }
                    // Aggregated upstream failures may disagree about execution.
                    "errors" | "causes" | "upstreamErrors" => true,
                    _ => false,
                };
                let confirmed_revert_reason = confirmed_message_field == Some(key.as_str())
                    && child.as_str().is_some_and(explicit_revert);
                let child_path = if confirmed_revert_reason {
                    RevertPath::Reason
                } else {
                    path.child(key, child)
                };
                inspect_transient(child, child_path, depth + 1, budget, evidence);
                if *budget == 0 {
                    // A partially inspected payload cannot confirm a revert.
                    evidence.uncertain = true;
                    break;
                }
            }
        }
        Value::Array(values) => {
            for child in values {
                inspect_transient(child, RevertPath::Unrecognized, depth + 1, budget, evidence);
                if *budget == 0 {
                    evidence.uncertain = true;
                    break;
                }
            }
        }
        Value::String(message) => {
            // Hex revert bytes do not carry gateway diagnostics.
            if message
                .strip_prefix("0x")
                .is_some_and(|hex| hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
            {
                return;
            }
            if message.len() > MAX_ERROR_MESSAGE_BYTES {
                evidence.uncertain = true;
            } else if !matches!(path, RevertPath::Reason)
                && let Some(diagnostic) = transient_diagnostic(&message.to_ascii_lowercase())
            {
                evidence.uncertain = true;
                evidence.diagnostic.get_or_insert(diagnostic);
            }
        }
        _ => {}
    }
}

fn has_confirmed_revert(value: &Value) -> bool {
    let details = value.get("details");
    let confirmed_here = RevertPath::Error.confirmed_message_field(value).is_some()
        || details.is_some_and(|details| {
            RevertPath::Details
                .confirmed_message_field(details)
                .is_some()
        });

    let mut causes = value
        .as_object()
        .into_iter()
        .flatten()
        .flat_map(|(key, child)| match RevertPath::Error.child(key, child) {
            RevertPath::Error => [Some(child), None],
            RevertPath::Details | RevertPath::DataWrapper => {
                ["error", "cause"].map(|key| child.get(key))
            }
            _ => [None, None],
        })
        .flatten()
        .filter(|child| !child.is_null())
        .peekable();

    // A wrapper can defer to its cause. All recognized causes must agree.
    if causes.peek().is_some() {
        causes.all(has_confirmed_revert)
    } else {
        confirmed_here
    }
}

fn confirms_revert_code(value: &Value, code_field: &str, message_field: &str) -> bool {
    match value.get(code_field).and_then(Value::as_i64) {
        Some(3) => true,
        Some(-32000) => value
            .get(message_field)
            .and_then(Value::as_str)
            .is_some_and(|message| {
                message.len() <= MAX_ERROR_MESSAGE_BYTES && explicit_revert(message)
            }),
        _ => false,
    }
}

fn explicit_revert(message: &str) -> bool {
    message
        .to_ascii_lowercase()
        .strip_prefix("execution reverted")
        .is_some_and(|tail| tail.is_empty() || tail.starts_with(':'))
}

fn transient_diagnostic(message: &str) -> Option<&'static str> {
    if message.contains("historical state") && message.contains("not available") {
        return Some("historical state not available");
    }
    [
        "missing trie node",
        "state not available",
        "state is not available",
        "state is not present",
        "requested state",
        "missing state",
        "state pruned",
        "pruned state",
        "header not found",
        "block not found",
        "unknown block",
        "endpoint missing data",
        "remote endpoint does not have this data",
        "requested block is not available",
        "archive data unavailable",
        "limit exceeded",
        "out of gas",
        "too many requests",
        "service unavailable",
        "bad gateway",
        "rate limit",
        "timeout",
        "timed out",
        "connection reset",
        "connection refused",
        "temporarily unavailable",
        "context canceled",
        "deadline has elapsed",
        "invalid params",
        "upstreams exhausted",
    ]
    .into_iter()
    .find(|diagnostic| message.contains(diagnostic))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rpc_error(status: StatusCode, error: Value) -> RpcError {
        parse_response::<String>(
            status,
            &serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": 1, "error": error})).unwrap(),
        )
        .unwrap_err()
    }

    #[test]
    fn classifies_direct_and_wrapped_rpc_reverts() {
        let custom = json!({"code": 3, "message": "execution reverted: private provider detail", "data": "0x1234abcd"});
        let wrapped = json!({
            "code": -32603,
            "message": "forwarding failed",
            "data": {"error": {
                "code": "ErrEndpointExecutionException",
                "details": {"normalizedCode": 3},
                "cause": {"code": 3, "message": "execution reverted: missing state", "data": "0x"}
            }}
        });
        for (status, error) in [
            (
                StatusCode::OK,
                json!({"code": 3, "message": "execution reverted"}),
            ),
            (
                StatusCode::OK,
                json!({"code": 3, "message": "execution reverted", "data": ""}),
            ),
            (StatusCode::OK, custom.clone()),
            (
                StatusCode::OK,
                json!({"code": -32000, "message": "Execution reverted: custom error"}),
            ),
            (
                StatusCode::OK,
                json!({
                    "code": -32603,
                    "data": {"code": "ErrEndpointExecutionException", "details": {"normalizedCode": 3, "originalMessage": "execution reverted: missing state"}}
                }),
            ),
            (StatusCode::OK, wrapped.clone()),
            (StatusCode::BAD_REQUEST, wrapped.clone()),
            (StatusCode::UNPROCESSABLE_ENTITY, wrapped),
        ] {
            let error = rpc_error(status, error);
            assert_eq!(
                error.kind(true),
                ChainReadFailureKind::Reverted,
                "{error:?}"
            );
            assert_eq!(error.kind(false), ChainReadFailureKind::Transport);
        }

        let error = rpc_error(StatusCode::OK, custom.clone());
        let RpcError::Http {
            status,
            error: Some(payload),
        } = &error
        else {
            panic!("expected preserved HTTP and JSON-RPC fields");
        };
        assert_eq!(*status, StatusCode::OK);
        assert_eq!(payload.code.as_ref(), Some(&custom["code"]));
        assert_eq!(payload.message.as_deref(), custom["message"].as_str());
        assert_eq!(payload.data.as_ref(), Some(&custom["data"]));
        let diagnostic = error.diagnostic(error.kind(true));
        assert!(diagnostic.contains("execution reverted"));
        assert!(!diagnostic.contains("private provider detail"));
        assert!(!diagnostic.contains("1234abcd"));
    }

    #[test]
    fn keeps_ambiguous_gateway_and_node_errors_retryable() {
        for message in [
            "missing trie node",
            "header not found",
            "state not available",
            "state pruned",
            "unknown block",
            "cannot determine whether the execution reverted",
        ] {
            assert_eq!(
                rpc_error(StatusCode::OK, json!({"code": -32000, "message": message})).kind(true),
                ChainReadFailureKind::Transport,
                "{message}"
            );
        }

        let revert = json!({"code": 3, "message": "execution reverted"});
        for status in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert_eq!(
                rpc_error(status, revert.clone()).kind(true),
                ChainReadFailureKind::Transport
            );
            assert_eq!(
                parse_response::<String>(status, b"gateway temporarily unavailable")
                    .unwrap_err()
                    .kind(true),
                ChainReadFailureKind::Transport
            );
        }
        let mut too_deep = revert.clone();
        for _ in 0..MAX_ERROR_DEPTH {
            too_deep = json!({"code": -32603, "cause": too_deep});
        }
        for error in [
            too_deep,
            json!({"code": 3, "cause": {"code": -32000, "message": "unknown block"}}),
            json!({"code": "ErrUpstreamsExhausted", "cause": revert}),
            json!({"code": -32603, "data": {"errors": [{"code": 429}, revert], "cause": revert}}),
            json!({"code": -32603, "data": {"unrelated": revert}}),
            json!({"code": 3, "details": {"originalMessage": "state pruned"}}),
            json!({"code": -32603, "data": {"code": "ErrUpstreamsExhausted", "cause": revert}}),
            json!({"code": 3, "cause": {"code": -32000, "message": "requested state is not present"}}),
            json!({"code": 3, "details": {"statusCode": 503}}),
            json!({"code": 3, "cause": {"code": -32005}}),
            json!({"code": -32602, "cause": revert}),
        ] {
            assert_eq!(
                rpc_error(StatusCode::OK, error).kind(true),
                ChainReadFailureKind::Transport
            );
        }
    }

    #[test]
    fn rejects_nested_transient_evidence_and_unqualified_revert_messages() {
        use crate::onchain::refresh::ReadError;
        let revert = json!({"code": 3, "message": "execution reverted"});
        for error in [
            json!({"code": -32603, "message": "forwarding failed", "data": {"statusCode": 503, "error": revert}}),
            json!({"code": 3, "data": {"code": -32000, "message": "missing trie node"}}),
            json!({"code": 3, "data": {"details": [{"arbitrary": {"code": -32005}}]}}),
            json!({"code": 3, "data": {"details": [{"arbitrary": {"httpStatus": "429"}}]}}),
            json!({"code": 3, "data": {"details": [{"arbitrary": {"status": 502}}]}}),
            json!({"code": 3, "data": {"upstream": ["header not found", "state not available"]}}),
            json!({"code": 3, "message": "execution reverted", "details": {"code": 3, "message": "execution reverted: upstream timeout"}}),
            json!({"code": 3, "message": "execution reverted", "originalCode": 3, "originalMessage": "execution reverted: upstream timeout"}),
            json!({"code": 3, "message": "execution reverted", "details": {"code": -32000}}),
            json!({"code": 3, "message": "execution reverted", "details": {"originalCode": -32000}}),
            json!({"code": 3, "message": "execution reverted", "details": {"normalizedCode": -32000}}),
            json!({"code": 3, "message": "execution reverted", "data": {"upstream": ["execution reverted status unknown: upstream timeout"]}}),
            json!({"code": 3, "message": "execution reverted", "data": {"upstream": [{"code": 3, "message": "execution reverted: upstream timeout"}]}}),
            json!({"code": 3, "message": "execution reverted", "data": {"upstream": {"cause": {"code": 3, "message": "execution reverted: upstream timeout"}}}}),
            json!({"code": 3, "message": "execution reverted", "details": {"details": {"code": 3, "message": "execution reverted: upstream timeout"}}}),
            json!({"code": 3, "message": "execution reverted", "data": {"upstream": ["execution reverted: upstream timeout"]}}),
            json!({"code": 3, "message": "execution reverted", "data": {"message": "execution reverted: upstream timeout"}}),
            json!({"code": 3, "message": "execution reverted", "originalMessage": "execution reverted: upstream timeout"}),
            json!({"code": 3, "message": "execution reverted status unknown: upstream timeout"}),
            json!({"code": -32000, "message": "execution reverted reason unknown"}),
            json!({"code": -32000, "message": "revert"}),
            json!({"code": -32000, "message": "revert: forwarder rejected request"}),
        ] {
            let failure = ReadError::rpc(rpc_error(StatusCode::OK, error.clone()), true);
            assert_eq!(failure.kind, ChainReadFailureKind::Transport, "{error}");
            assert!(failure.retryable, "{error}");
        }
    }

    #[test]
    fn rejects_nested_non_revert_codes_and_archive_message_variants() {
        use crate::onchain::refresh::ReadError;
        for data in [
            json!({"code": -32000, "message": "requested state is not present"}),
            json!([{"container": {"code": -32000, "message": "request failed"}}]),
            json!({"container": {"code": -32042, "message": "provider error"}}),
            json!({"code": -32603, "cause": {"code": 3, "message": "execution reverted"}}),
            json!({"message": "state is not available"}),
            json!("state is not present"),
            json!("requested state unavailable"),
            json!("missing state"),
        ] {
            let error = rpc_error(
                StatusCode::OK,
                json!({
                    "code": 3, "message": "execution reverted", "data": data
                }),
            );
            let failure = ReadError::rpc(error, true);
            assert_eq!(failure.kind, ChainReadFailureKind::Transport, "{data}");
            assert!(failure.retryable, "{data}");
        }
    }

    #[test]
    fn checks_all_numeric_codes_in_erpc_execution_details() {
        use crate::onchain::refresh::ReadError;

        for (error_details, expected) in [
            (
                json!({"normalizedCode": 3, "originalCode": -32042, "originalMessage": "provider error"}),
                ChainReadFailureKind::Transport,
            ),
            (
                json!({"normalizedCode": -32042, "originalCode": 3}),
                ChainReadFailureKind::Transport,
            ),
            (
                json!({"code": -32042, "normalizedCode": 3}),
                ChainReadFailureKind::Transport,
            ),
            (
                json!({"normalizedCode": 3, "originalCode": -32000, "originalMessage": "execution reverted: missing state"}),
                ChainReadFailureKind::Reverted,
            ),
            (
                json!({"normalizedCode": 3, "originalCode": -32000, "message": "Execution Reverted: missing state"}),
                ChainReadFailureKind::Transport,
            ),
        ] {
            let error = rpc_error(
                StatusCode::OK,
                json!({
                    "code": -32603,
                    "data": {"code": "ErrEndpointExecutionException", "details": error_details},
                }),
            );
            let failure = ReadError::rpc(error, true);
            assert_eq!(failure.kind, expected, "{error_details}");
            assert_eq!(
                failure.retryable,
                expected != ChainReadFailureKind::Reverted
            );
        }
    }

    #[test]
    fn keeps_explicit_revert_reasons_separate_from_nested_gateway_failures() {
        use crate::onchain::refresh::ReadError;

        for code in [3, -32000] {
            for message in [
                "execution reverted: missing state",
                "Execution Reverted: header not found",
            ] {
                let error = rpc_error(StatusCode::OK, json!({"code": code, "message": message}));
                let failure = ReadError::rpc(error, true);
                assert_eq!(
                    failure.kind,
                    ChainReadFailureKind::Reverted,
                    "{code}: {message}"
                );
                assert!(!failure.retryable);
            }
        }

        let error = rpc_error(
            StatusCode::OK,
            json!({
                "code": 3,
                "message": "execution reverted: missing state",
                "data": {"code": -32000, "message": "requested state is not present"}
            }),
        );
        let failure = ReadError::rpc(error, true);
        assert_eq!(failure.kind, ChainReadFailureKind::Transport);
        assert!(failure.retryable);
    }

    #[test]
    fn preserves_historical_fallback_for_long_rpc_messages() {
        let trailing_detail = "private provider detail ".repeat(MAX_ERROR_MESSAGE_BYTES);
        let message = format!("endpoint missing data: missing trie node {trailing_detail}");
        let error = rpc_error(StatusCode::OK, json!({"code": -32000, "message": message}));
        assert_eq!(error.kind(true), ChainReadFailureKind::Transport);
        assert!(error.historical_state_unavailable());
        assert!(
            !error
                .diagnostic(error.kind(true))
                .contains("private provider detail")
        );
    }

    #[test]
    fn keeps_missing_and_invalid_rpc_results_as_decode_errors() {
        for body in [
            &b"not json"[..],
            b"7",
            b"null",
            b"{}",
            b"{\"result\":null}",
            b"{\"result\":42}",
        ] {
            assert_eq!(
                parse_response::<String>(StatusCode::OK, body)
                    .unwrap_err()
                    .kind(true),
                ChainReadFailureKind::Decode
            );
        }
    }

    #[tokio::test]
    async fn preserves_transport_failures_and_request_timeouts() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/private-path", listener.local_addr().unwrap());
        let client = Client::builder()
            .timeout(std::time::Duration::from_millis(100))
            .build()
            .unwrap();
        let error = request::<String>(&client, &url, json!({}))
            .await
            .unwrap_err();
        assert!(matches!(error, RpcError::Timeout { .. }));
        assert_eq!(error.kind(true), ChainReadFailureKind::Transport);
        assert!(!error.diagnostic(error.kind(true)).contains("private-path"));
        drop(listener);

        let error = request::<String>(&client, &url, json!({}))
            .await
            .unwrap_err();
        assert!(matches!(error, RpcError::Transport { .. }));
        assert_eq!(error.kind(true), ChainReadFailureKind::Transport);
        assert!(!error.diagnostic(error.kind(true)).contains("private-path"));
    }
}
