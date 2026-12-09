use std::fmt;

#[derive(Debug)]
pub enum CliError {
    Usage(String),
    Api(String),
    Auth(String),
    UnknownTopic(String),
    /// A well-formed `consume` that was rejected as a ConsumeShortfall — not a
    /// usage mistake or an API failure, but still not success, so scripts get
    /// a non-zero exit instead of having to parse stdout for "shortfall".
    Shortfall(String),
    /// A receipt that does not verify (`verify-receipt`): the answer is
    /// "no", which a script must not mistake for a usage or API failure.
    Invalid(String),
    /// A reservation that is not active any more (committed, released or
    /// expired) or not found: `commit`/`release`/`refresh` changed nothing,
    /// and retrying will not help.
    NotActive(String),
}

impl CliError {
    pub fn exit_code(&self) -> i32 {
        match self {
            CliError::Usage(_) => 1,
            CliError::Api(_) => 2,
            CliError::Auth(_) => 3,
            CliError::UnknownTopic(_) => 4,
            CliError::Shortfall(_) => 1,
            CliError::Invalid(_) => 5,
            CliError::NotActive(_) => 6,
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CliError::Usage(m)
            | CliError::Api(m)
            | CliError::Auth(m)
            | CliError::UnknownTopic(m)
            | CliError::Shortfall(m)
            | CliError::Invalid(m)
            | CliError::NotActive(m) => write!(f, "{m}"),
        }
    }
}

/// Whether an API error is buckette-core's answer to a transaction id
/// already used up: `409 transaction_id_used` on reserve, grow and transfer
///. The `Api` text is `HTTP <code>: <body>`, so
/// the code is matched as the JSON string in the body. A core older than
/// that answered reserve and grow `400 invalid_operation` with a message
/// starting "transactionId already used", which is still recognised.
pub fn is_transaction_id_used(message: &str) -> bool {
    message.contains("\"transaction_id_used\"") || message.contains("transactionId already used")
}

/// Whether an API error is buckette-core's answer to a transaction id
/// reused with a different request: `409 idempotency_key_mismatch` on
/// consume, split, reserve, grow and transfer (split answered `idempotency_key_conflict` before).
pub fn is_idempotency_key_mismatch(message: &str) -> bool {
    message.contains("\"idempotency_key_mismatch\"") || message.contains("\"idempotency_key_conflict\"")
}

#[cfg(test)]
mod tests {
    use super::{is_idempotency_key_mismatch, is_transaction_id_used};

    #[test]
    fn recognises_a_mismatch() {
        assert!(is_idempotency_key_mismatch(
            r#"HTTP 409: {"errCode":"idempotency_key_mismatch","errMessage":"rrvTransactionId was already used ..."}"#
        ));
        assert!(!is_idempotency_key_mismatch(r#"HTTP 409: {"errCode":"transaction_id_used","errMessage":"..."}"#));
        assert!(!is_transaction_id_used(r#"HTTP 409: {"errCode":"idempotency_key_mismatch","errMessage":"..."}"#));
    }

    #[test]
    fn recognises_the_code_and_the_old_message() {
        assert!(is_transaction_id_used(
            r#"HTTP 409: {"errCode":"transaction_id_used","errMessage":"transactionId already used for a reservation: ..."}"#
        ));
        assert!(is_transaction_id_used(r#"HTTP 409: {"errCode":"transaction_id_used","errMessage":"trTransactionId was already used"}"#));
        assert!(is_transaction_id_used(
            r#"HTTP 400: {"errCode":"invalid_operation","errMessage":"transactionId already used for a reservation"}"#
        ));
        assert!(!is_transaction_id_used(r#"HTTP 400: {"errCode":"invalid_operation","errMessage":"rrvTransactionId must not be empty"}"#));
    }
}
