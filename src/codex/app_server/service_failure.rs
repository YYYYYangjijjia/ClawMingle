//! Safe classification of native model errors, separate from quota admission.
//! Never retain raw messages, headers, URLs, account IDs or tool/user content.
use serde_json::Value;

#[derive(Clone, Debug, thiserror::Error)]
#[error("{kind}")]
pub(crate) struct ServiceFailure {
    pub kind: &'static str,
    pub native_code: &'static str,
    pub http_status: Option<u16>,
}
impl ServiceFailure {
    /// Only native model error envelopes may enter this function.
    pub fn from_native(error: &Value) -> Option<Self> {
        if !error.is_object() || error.as_object()?.is_empty() {
            return None;
        }
        let info = &error["codexErrorInfo"];
        let code = info.as_str().or_else(|| {
            info.as_object()
                .and_then(|o| o.keys().next().map(String::as_str))
        });
        let status = info
            .get("httpStatusCode")
            .and_then(Value::as_u64)
            .or_else(|| {
                info.as_object().and_then(|o| {
                    o.values()
                        .find_map(|v| v.get("httpStatusCode").and_then(Value::as_u64))
                })
            })
            .and_then(|v| u16::try_from(v).ok())
            .filter(|v| (100..=599).contains(v));
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let unauthorized_text = ["401 unauthorized", "http 401", "status: 401", "status 401"]
            .iter()
            .any(|term| message.contains(term));
        let authentication = status == Some(401)
            || (status.is_none()
                && (code == Some("unauthorized")
                    || unauthorized_text
                    || [
                        "refresh_token_reused",
                        "refresh_token_expired",
                        "refresh_token_invalidated",
                        "your refresh token",
                        "you are not logged in",
                        "not authenticated",
                        "missing authentication",
                    ]
                    .iter()
                    .any(|term| message.contains(term))));
        let forbidden = status == Some(403)
            || (status.is_none()
                && ["403 forbidden", "http 403", "status: 403", "status 403"]
                    .iter()
                    .any(|term| message.contains(term)));
        // Existing ModelFailure owns the quota gate and retry policy.
        if super::admission::ModelFailure::from_native(error).is_some() {
            return None;
        }
        let (kind, http_status) = if authentication {
            (
                "model_authentication_required",
                status.or(unauthorized_text.then_some(401)),
            )
        } else if forbidden {
            ("model_access_denied", Some(403))
        } else if status.is_some_and(|s| s >= 500) {
            ("model_service_unavailable", status)
        } else if code == Some("contextWindowExceeded") {
            ("model_context_limit", status)
        } else if matches!(code, Some("badRequest" | "invalidRequest"))
            || status.is_some_and(|s| (400..500).contains(&s) && s != 408)
        {
            ("model_request_rejected", status)
        } else if matches!(
            code,
            Some(
                "httpConnectionFailed"
                    | "responseStreamConnectionFailed"
                    | "responseStreamDisconnected"
            )
        ) {
            ("model_connection_failed", status)
        } else {
            ("model_backend_error", status)
        };
        let native_code = match code {
            Some("unauthorized") => "unauthorized",
            Some("badRequest") => "badRequest",
            Some("invalidRequest") => "invalidRequest",
            Some("contextWindowExceeded") => "contextWindowExceeded",
            Some("httpConnectionFailed") => "httpConnectionFailed",
            Some("responseStreamConnectionFailed") => "responseStreamConnectionFailed",
            Some("responseStreamDisconnected") => "responseStreamDisconnected",
            Some("internalServerError") => "internalServerError",
            _ => "other",
        };
        Some(Self {
            kind,
            native_code,
            http_status,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn native_auth_errors_keep_only_a_safe_fixed_category() {
        for error in [
            json!({"codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":401}},"message":"private upstream body"}),
            json!({"codexErrorInfo":"other","message":"unexpected status 401 Unauthorized: private upstream body"}),
            json!({"message":"Your refresh token could not be refreshed: refresh_token_reused"}),
        ] {
            let failure = ServiceFailure::from_native(&error).unwrap();
            assert_eq!(failure.kind, "model_authentication_required");
            if error["message"]
                .as_str()
                .is_some_and(|m| m.contains("refresh_token_reused"))
            {
                assert_eq!(failure.http_status, None);
            } else {
                assert_eq!(failure.http_status, Some(401));
            }
            assert!(!format!("{failure:?}").contains("private"));
        }
    }
    #[test]
    fn forbidden_does_not_claim_expired_credentials_and_arbitrary_numbers_are_not_statuses() {
        assert_eq!(
            ServiceFailure::from_native(&json!({"message":"unexpected status 403 Forbidden"}))
                .unwrap()
                .kind,
            "model_access_denied"
        );
        assert_eq!(
            ServiceFailure::from_native(&json!({"message":"document 401 has an invalid field"}))
                .unwrap()
                .http_status,
            None
        );
        assert_eq!(
            ServiceFailure::from_native(&json!({"codexErrorInfo":"private-account-label"}))
                .unwrap()
                .native_code,
            "other"
        );
    }
    #[test]
    fn quota_and_rate_limits_keep_the_existing_admission_classifier() {
        for error in [
            json!({"codexErrorInfo":"usageLimitExceeded"}),
            json!({"codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":429}}}),
        ] {
            assert!(ServiceFailure::from_native(&error).is_none());
            assert!(super::super::admission::ModelFailure::from_native(&error).is_some());
        }
    }
    #[test]
    fn structured_status_overrides_message_hints_and_request_errors_are_not_network_errors() {
        for status in [400, 404, 422] {
            let failure = ServiceFailure::from_native(
                &json!({"codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":status}}}),
            )
            .unwrap();
            assert_eq!(failure.kind, "model_request_rejected");
            assert_eq!(failure.http_status, Some(status));
        }
        for (status, expected) in [
            (403, "model_access_denied"),
            (503, "model_service_unavailable"),
        ] {
            let failure = ServiceFailure::from_native(&json!({"codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":status}},"message":"Old attempt: 401 Unauthorized"})).unwrap();
            assert_eq!(failure.kind, expected);
            assert_eq!(failure.http_status, Some(status));
        }
    }
}
