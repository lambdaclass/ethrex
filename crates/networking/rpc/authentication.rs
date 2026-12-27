use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use axum_extra::{
    TypedHeader,
    headers::{Authorization, authorization::Bearer},
    typed_header::TypedHeaderRejection,
};
use bytes::Bytes;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, warn};

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub enum AuthenticationError {
    InvalidIssuedAtClaim,
    TokenDecodingError,
    MissingAuthentication,
}

impl AuthenticationError {
    /// Plain-text reason sent with the 401, worded like geth's.
    fn reason(&self) -> &'static str {
        match self {
            AuthenticationError::MissingAuthentication => "missing token",
            AuthenticationError::TokenDecodingError => "invalid token",
            AuthenticationError::InvalidIssuedAtClaim => "stale or future token",
        }
    }
}

/// Pre-built JWT verifier shared across Auth-RPC requests, avoiding per-request
/// `DecodingKey` and `Validation` (`HashSet<String>`) heap allocations.
#[derive(Clone)]
pub(crate) struct JwtVerifier {
    decoding_key: std::sync::Arc<DecodingKey>,
    validation: std::sync::Arc<Validation>,
}

impl JwtVerifier {
    pub(crate) fn new(secret: &Bytes) -> Self {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.validate_exp = false;
        validation.set_required_spec_claims(&["iat"]);
        Self {
            decoding_key: std::sync::Arc::new(DecodingKey::from_secret(secret)),
            validation: std::sync::Arc::new(validation),
        }
    }

    fn validate(&self, token: &str) -> Result<(), AuthenticationError> {
        let issued_at = self.issued_at(token)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| AuthenticationError::InvalidIssuedAtClaim)?
            .as_secs();
        check_issued_at(issued_at, now)
    }

    /// The `iat` claim of `token`, once its signature and claims are verified.
    fn issued_at(&self, token: &str) -> Result<u64, AuthenticationError> {
        decode::<Claims>(token, &self.decoding_key, &self.validation)
            .map(|token_data| token_data.claims.iat)
            .map_err(|_| AuthenticationError::TokenDecodingError)
    }
}

/// Auth-RPC router middleware: rejects a request without a valid JWT before its body is
/// read. Like geth and reth, the rejection is an HTTP 401 with a plain-text reason, not a
/// JSON-RPC error, since no request has been parsed to take an id from.
pub(crate) async fn require_jwt(
    State(verifier): State<JwtVerifier>,
    auth_header: Result<TypedHeader<Authorization<Bearer>>, TypedHeaderRejection>,
    request: Request,
    next: Next,
) -> Response {
    // A malformed `Authorization` header is no better than a missing one.
    let result = match auth_header {
        Ok(TypedHeader(header)) => verifier.validate(header.token()),
        Err(_) => Err(AuthenticationError::MissingAuthentication),
    };
    match result {
        Ok(()) => next.run(request).await,
        Err(error) => {
            if error == AuthenticationError::MissingAuthentication {
                // A request without any token is what a scan of an exposed port sends, so
                // it is only logged at debug level.
                debug!("Rejected Auth-RPC request: {}", error.reason());
            } else {
                // Without this, a wrong secret only shows up on this side as the consensus
                // layer having gone silent.
                warn!(
                    "Rejected Auth-RPC request: {}. Check that the consensus client uses this node's JWT secret and that both clocks are in sync",
                    error.reason()
                );
            }
            (StatusCode::UNAUTHORIZED, error.reason()).into_response()
        }
    }
}

// JWT claims struct
#[derive(Debug, Serialize, Deserialize)]
struct Claims {
    iat: u64,
    id: Option<String>,
    clv: Option<String>,
}

/// Checks that a token issued at `issued_at` is at most 60 seconds from `now`, either way,
/// both in seconds since the Unix epoch.
fn check_issued_at(issued_at: u64, now: u64) -> Result<(), AuthenticationError> {
    // Unsigned distance: any `iat` a token carries, up to u64::MAX, compares without
    // overflowing or wrapping.
    if now.abs_diff(issued_at) > 60 {
        return Err(AuthenticationError::InvalidIssuedAtClaim);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use jsonwebtoken::{EncodingKey, Header, encode};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[derive(Debug, Serialize, Deserialize)]
    struct FaultyClaims {
        id: Option<String>,
        clv: Option<String>,
    }

    #[test]
    fn test_iat_missing_fails() {
        // Our `Claims` type expect `iat` so JWTs with it would simply fail to deserialize.
        let secret = Bytes::from("my_secret_key");
        let faulty_claims = FaultyClaims {
            id: None,
            clv: None,
        };
        let token = encode(
            &Header::default(),
            &faulty_claims,
            &EncodingKey::from_secret(&secret),
        )
        .unwrap();

        let res = JwtVerifier::new(&secret).validate(&token);
        assert_eq!(res.unwrap_err(), AuthenticationError::TokenDecodingError);
    }

    /// The clock reading the tests below validate at, so no answer depends on when they run.
    const NOW: u64 = 1_750_000_000;

    /// A token signed with `secret` whose `iat` claim is `iat`. The claim is a `u64` here,
    /// so the token carries this exact `iat` on any target.
    fn token_issued_at(secret: &Bytes, iat: u64) -> String {
        #[derive(Serialize)]
        struct TestClaims {
            iat: u64,
        }
        encode(
            &Header::default(),
            &TestClaims { iat },
            &EncodingKey::from_secret(secret),
        )
        .unwrap()
    }

    /// [`JwtVerifier::validate`] with the clock reading `now`.
    fn validate_at(secret: &Bytes, token: &str, now: u64) -> Result<(), AuthenticationError> {
        JwtVerifier::new(secret)
            .issued_at(token)
            .and_then(|issued_at| check_issued_at(issued_at, now))
    }

    #[test]
    fn test_iat_zero_fails() {
        let secret = Bytes::from("my_secret_key");
        let token = token_issued_at(&secret, 0);
        assert_eq!(
            validate_at(&secret, &token, NOW).unwrap_err(),
            AuthenticationError::InvalidIssuedAtClaim
        );
    }

    #[test]
    fn test_iat_too_old_fails() {
        let secret = Bytes::from("my_secret_key");
        for iat in [NOW - 120, NOW - 61] {
            let token = token_issued_at(&secret, iat);
            assert_eq!(
                validate_at(&secret, &token, NOW).unwrap_err(),
                AuthenticationError::InvalidIssuedAtClaim,
                "iat {iat}"
            );
        }
    }

    #[test]
    fn test_iat_future_fails() {
        let secret = Bytes::from("my_secret_key");
        for iat in [NOW + 120, NOW + 61] {
            let token = token_issued_at(&secret, iat);
            assert_eq!(
                validate_at(&secret, &token, NOW).unwrap_err(),
                AuthenticationError::InvalidIssuedAtClaim,
                "iat {iat}"
            );
        }
    }

    #[test]
    fn test_iat_within_range_passes() {
        let secret = Bytes::from("my_secret_key");
        for iat in [NOW - 60, NOW - 59, NOW, NOW + 59, NOW + 60] {
            let token = token_issued_at(&secret, iat);
            assert!(validate_at(&secret, &token, NOW).is_ok(), "iat {iat}");
        }
    }

    #[test]
    fn test_iat_two_to_the_63_seconds_ahead_fails() {
        // `iat - now` is 2^63, one past i64::MAX. Signed arithmetic on it overflows, or
        // wraps to i64::MIN, whose `abs()` is still negative and fits the 60-second window.
        let secret = Bytes::from("my_secret_key");
        let iat = NOW + (1 << 63);
        let token = token_issued_at(&secret, iat);
        let res = validate_at(&secret, &token, NOW);
        assert_eq!(res.unwrap_err(), AuthenticationError::InvalidIssuedAtClaim);
    }

    #[test]
    fn test_current_iat_passes_with_the_clock() {
        // The production path reads the clock itself.
        let secret = Bytes::from("my_secret_key");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let token = token_issued_at(&secret, now);
        assert!(JwtVerifier::new(&secret).validate(&token).is_ok());
    }
}
