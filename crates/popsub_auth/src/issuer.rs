//! Tokens signed by an application's own backend: the issuers PopSub
//! trusts, how their tokens are checked, and the identity a checked token
//! gives.
//!
//! An application gives PopSub its backend's public key, and the backend
//! signs a short-lived token for each signed-in user, naming what the user
//! may subscribe and publish to:
//!
//! ```json
//! {"iss": "myapp", "sub": "user-42", "exp": 1764300000,
//!  "popsub": {"subscribe": ["chat/#"], "publish": ["chat/#"]}}
//! ```
//!
//! The user is `myapp:user-42`. Local usernames can't contain `:`, so the
//! two never collide. Its permissions come only from the token, it is never
//! an admin, and since nothing can revoke such a token before it expires,
//! one that lives longer than the configured maximum is refused.

use chrono::Utc;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use serde::Deserialize;

use crate::error::{AuthError, Result};
use crate::permission::{TopicPermission, validate_pattern};

/// The longest `sub` an issuer's token may carry, in characters.
pub const MAX_SUBJECT_CHARS: usize = 128;

/// The most topic patterns one issuer's token may grant, across subscribe
/// and publish.
pub const MAX_GRANTS: usize = 100;

/// One application backend whose tokens PopSub accepts.
///
/// Its `Debug` output names the issuer and algorithm, never the key.
#[derive(Clone)]
pub struct Issuer {
    /// The name its tokens carry as `iss`, and the prefix of their usernames.
    name: String,
    /// The signature algorithm its tokens must use.
    algorithm: Algorithm,
    /// The public key its tokens are checked against.
    key: DecodingKey,
}

impl std::fmt::Debug for Issuer {
    /// Writes the issuer's name and algorithm, leaving out the key.
    ///
    /// Args:
    ///     f: The formatter to write to.
    ///
    /// Returns:
    ///     The formatter's result.
    ///
    /// Raises:
    ///     std::fmt::Error: When the formatter fails to write.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Issuer")
            .field("name", &self.name)
            .field("algorithm", &self.algorithm)
            .finish_non_exhaustive()
    }
}

/// What an issuer's token grants, under its `popsub` claim.
#[derive(Debug, Default, Deserialize)]
struct Grants {
    /// Topic patterns the user may subscribe to.
    #[serde(default)]
    subscribe: Vec<String>,
    /// Topic patterns the user may publish to.
    #[serde(default)]
    publish: Vec<String>,
}

/// The claims PopSub reads from an issuer's token. `iss` and `exp` are
/// checked by the decoder; other claims are ignored.
#[derive(Debug, Deserialize)]
struct IssuedClaims {
    /// The user, as the issuer names it.
    sub: String,
    /// When the token expires, in seconds since the Unix epoch.
    exp: usize,
    /// What the user may do. Absent grants nothing.
    #[serde(default)]
    popsub: Grants,
}

/// Who a checked issuer token says the user is, and what they may do.
#[derive(Debug, Clone, PartialEq)]
pub struct IssuedIdentity {
    /// `<issuer>:<sub>`.
    pub username: String,
    /// When the token expires, in seconds since the Unix epoch.
    pub exp: usize,
    /// One permission per pattern, merging a pattern granted for both.
    pub permissions: Vec<TopicPermission>,
}

impl Issuer {
    /// Builds an issuer from its public key in PEM form.
    ///
    /// Args:
    ///     name: The `iss` its tokens carry: 1 to 64 letters, digits, `_`,
    ///         `.` or `-`.
    ///     algorithm: `EdDSA` (an Ed25519 key), `ES256` (a P-256 key) or
    ///         `RS256` (an RSA key).
    ///     pem: The public key, as a `PUBLIC KEY` PEM block.
    ///
    /// Returns:
    ///     The issuer.
    ///
    /// Raises:
    ///     AuthError::Internal: When the name or algorithm isn't valid, or
    ///         the key doesn't parse as that algorithm's public key.
    pub fn from_pem(name: &str, algorithm: &str, pem: &[u8]) -> Result<Self> {
        let valid_name = (1..=64).contains(&name.len())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
        if !valid_name {
            return Err(AuthError::Internal(format!(
                "issuer name {name:?} must be 1 to 64 letters, digits, '_', '.' or '-'"
            )));
        }
        let bad_key =
            |e: jsonwebtoken::errors::Error| AuthError::Internal(format!("issuer {name}: {e}"));
        let (algorithm, key) = match algorithm {
            "EdDSA" => (
                Algorithm::EdDSA,
                DecodingKey::from_ed_pem(pem).map_err(bad_key)?,
            ),
            "ES256" => (
                Algorithm::ES256,
                DecodingKey::from_ec_pem(pem).map_err(bad_key)?,
            ),
            "RS256" => (
                Algorithm::RS256,
                DecodingKey::from_rsa_pem(pem).map_err(bad_key)?,
            ),
            other => {
                return Err(AuthError::Internal(format!(
                    "issuer {name}: unsupported algorithm {other:?}; use EdDSA, ES256 or RS256"
                )));
            }
        };
        Ok(Self {
            name: name.to_string(),
            algorithm,
            key,
        })
    }

    /// The name its tokens carry as `iss`.
    ///
    /// Returns:
    ///     The name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Checks a token against this issuer and reads the identity it gives.
    ///
    /// The signature must match this issuer's key and algorithm, `iss` must
    /// be its name, and `exp` must be in the future with no leeway and at
    /// most `max_lifetime_secs` away. `sub` must be 1 to `MAX_SUBJECT_CHARS`
    /// characters with no control characters, and every granted pattern
    /// must be valid, at most `MAX_GRANTS` of them.
    ///
    /// Args:
    ///     token: The encoded token.
    ///     max_lifetime_secs: The longest a token may still have to live.
    ///
    /// Returns:
    ///     The user and what they may do.
    ///
    /// Raises:
    ///     AuthError::TokenExpired: When `exp` has passed.
    ///     AuthError::JwtError: When the token is malformed, signed by
    ///         another key or algorithm, or names another issuer.
    ///     AuthError::InvalidToken: When it lives too long, or its `sub` or
    ///         grants aren't valid.
    pub fn verify(&self, token: &str, max_lifetime_secs: u64) -> Result<IssuedIdentity> {
        let mut validation = Validation::new(self.algorithm);
        validation.set_issuer(&[&self.name]);
        validation.set_required_spec_claims(&["exp", "iss", "sub"]);
        validation.validate_aud = false;
        validation.leeway = 0;
        let claims = decode::<IssuedClaims>(token, &self.key, &validation)
            .map_err(|e| match e.kind() {
                jsonwebtoken::errors::ErrorKind::ExpiredSignature => AuthError::TokenExpired,
                _ => AuthError::JwtError(e),
            })?
            .claims;
        let now = Utc::now().timestamp().max(0) as u64;
        if claims.exp as u64 > now.saturating_add(max_lifetime_secs) {
            return Err(AuthError::InvalidToken);
        }
        let valid_sub = (1..=MAX_SUBJECT_CHARS).contains(&claims.sub.chars().count())
            && !claims.sub.chars().any(char::is_control);
        if !valid_sub {
            return Err(AuthError::InvalidToken);
        }
        let Grants { subscribe, publish } = claims.popsub;
        if subscribe.len() + publish.len() > MAX_GRANTS {
            return Err(AuthError::InvalidToken);
        }
        let mut permissions: Vec<TopicPermission> = Vec::new();
        for (pattern, can_subscribe) in subscribe
            .into_iter()
            .map(|p| (p, true))
            .chain(publish.into_iter().map(|p| (p, false)))
        {
            validate_pattern(&pattern).map_err(|_| AuthError::InvalidToken)?;
            match permissions.iter_mut().find(|p| p.pattern == pattern) {
                Some(existing) if can_subscribe => existing.can_subscribe = true,
                Some(existing) => existing.can_publish = true,
                None => {
                    permissions.push(TopicPermission::new(pattern, can_subscribe, !can_subscribe))
                }
            }
        }
        Ok(IssuedIdentity {
            username: format!("{}:{}", self.name, claims.sub),
            exp: claims.exp,
            permissions,
        })
    }
}
