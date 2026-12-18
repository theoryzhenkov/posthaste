use super::*;

#[test]
fn message_event_topics_preserve_serialized_strings() {
    assert_eq!(EVENT_TOPIC_MESSAGE_UPDATED, "message.updated");
    assert_eq!(EVENT_TOPIC_MESSAGE_BODY_CACHED, "message.body_cached");
}

#[test]
fn service_error_kind_preserves_existing_codes() {
    let cases = [
        (
            ServiceError::from(GatewayError::Auth),
            ServiceErrorKind::AuthError,
            "auth_error",
        ),
        (
            ServiceError::from(GatewayError::StateMismatch),
            ServiceErrorKind::StateMismatch,
            "state_mismatch",
        ),
        (
            ServiceError::from(GatewayError::Network("timeout".to_string())),
            ServiceErrorKind::NetworkError,
            "network_error",
        ),
        (
            ServiceError::from(SecretStoreError::Unsupported("os".to_string())),
            ServiceErrorKind::SecretUnsupported,
            "secret_unsupported",
        ),
        (
            ServiceError::from(StoreError::NotFound("message:1".to_string())),
            ServiceErrorKind::NotFound,
            "not_found",
        ),
        (
            ServiceError::from(StoreError::Failure("disk full".to_string())),
            ServiceErrorKind::StorageFailure,
            "storage_failure",
        ),
        (
            ServiceError::from(ConfigError::Validation("bad source".to_string())),
            ServiceErrorKind::ConfigValidation,
            "config_validation",
        ),
        (
            ServiceError::from(ConfigError::Io("denied".to_string())),
            ServiceErrorKind::ConfigIo,
            "config_io",
        ),
    ];

    for (error, kind, code) in cases {
        assert_eq!(error.kind(), kind);
        assert_eq!(error.code(), code);
        assert_eq!(error.kind().code(), code);
    }
}
