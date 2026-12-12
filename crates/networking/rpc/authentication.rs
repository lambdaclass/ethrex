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
use jsonwebtoken::{Algorithm, DecodingKey, TokenData, Validation, decode};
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
        match decode::<Claims>(token, &self.decoding_key, &self.validation) {
            Ok(token_data) => {
                if invalid_issued_at_claim(token_data)? {
                    Err(AuthenticationError::InvalidIssuedAtClaim)
                } else {
                    Ok(())
                }
            }
            Err(_) => Err(AuthenticationError::TokenDecodingError),
        }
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
    iat: usize,
    id: Option<String>,
    clv: Option<String>,
}

/// Checks that the "iat" timestamp in the claim is less than 60 seconds from now
fn invalid_issued_at_claim(token_data: TokenData<Claims>) -> Result<bool, AuthenticationError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| AuthenticationError::InvalidIssuedAtClaim)?
        .as_secs();
    // Unsigned distance: any `iat` a token carries, up to u64::MAX, compares without
    // overflowing or wrapping.
    Ok(now.abs_diff(token_data.claims.iat as u64) > 60)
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

    #[test]
    fn test_iat_zero_fails() {
        let secret = Bytes::from("my_secret_key");
        let faulty_claims = Claims {
            iat: 0,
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
        assert_eq!(res.unwrap_err(), AuthenticationError::InvalidIssuedAtClaim);
    }

    #[test]
    fn test_iat_too_old_fails() {
        let secret = Bytes::from("my_secret_key");
        let old_iat = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 120;
        let faulty_claims = Claims {
            iat: old_iat as usize,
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
        assert_eq!(res.unwrap_err(), AuthenticationError::InvalidIssuedAtClaim);
    }

    #[test]
    fn test_iat_future_fails() {
        let secret = Bytes::from("my_secret_key");
        let future_iat = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 120;
        let faulty_claims = Claims {
            iat: future_iat as usize,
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
        assert_eq!(res.unwrap_err(), AuthenticationError::InvalidIssuedAtClaim);
    }

    #[test]
    fn test_iat_within_range_passes() {
        let secret = Bytes::from("my_secret_key");

        // Test with iat 59 seconds in the past
        let valid_iat = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 59;

        let valid_claims = Claims {
            iat: valid_iat as usize,
            id: None,
            clv: None,
        };
        let token = encode(
            &Header::default(),
            &valid_claims,
            &EncodingKey::from_secret(&secret),
        )
        .unwrap();
        let res = JwtVerifier::new(&secret).validate(&token);
        assert!(res.is_ok());

        // Test with iat 59 seconds in the future
        let valid_iat_future = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 59;
        let valid_claims_future = Claims {
            iat: valid_iat_future as usize,
            id: None,
            clv: None,
        };
        let token_future = encode(
            &Header::default(),
            &valid_claims_future,
            &EncodingKey::from_secret(&secret),
        )
        .unwrap();
        let res_future = JwtVerifier::new(&secret).validate(&token_future);
        assert!(res_future.is_ok());
    }

    #[test]
    fn test_iat_two_to_the_63_seconds_ahead_fails() {
        // `iat - now` is 2^63, one past i64::MAX. Signed arithmetic on it overflows, or
        // wraps to i64::MIN, whose `abs()` is still negative and fits the 60-second window.
        // The claim is a `u64` here, so the token carries this exact `iat` on any target.
        #[derive(Serialize)]
        struct TestClaims {
            iat: u64,
        }
        let secret = Bytes::from("my_secret_key");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let iat = now.wrapping_add(1 << 63);
        let token = encode(
            &Header::default(),
            &TestClaims { iat },
            &EncodingKey::from_secret(&secret),
        )
        .unwrap();
        let res = JwtVerifier::new(&secret).validate(&token);
        // `Claims::iat` is a `usize`: where it cannot hold this `iat`, the token does not
        // decode, and it is rejected all the same.
        let expected = if usize::try_from(iat).is_ok() {
            AuthenticationError::InvalidIssuedAtClaim
        } else {
            AuthenticationError::TokenDecodingError
        };
        assert_eq!(res.unwrap_err(), expected);
    }
}
