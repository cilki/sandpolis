use super::{LoginAttemptData, LoginRequest, LoginResponse};
use crate::user::UserManager;
use crate::user::server::{Claims, PasswordData};
use aws_lc_rs::pbkdf2;
use axum::Json;
use axum::extract::{self, ConnectInfo, State};
use sandpolis_instance::network::RequestResult;
use sandpolis_instance::realm::RealmName;
use sandpolis_instance::realm::server::AuthenticatedRealm;
use std::net::SocketAddr;
use std::time::SystemTime;
use totp_rs::Totp;
use tracing::{debug, error, info, warn};
use validator::Validate;

#[axum_macros::debug_handler]
pub async fn post_login(
    state: State<UserManager>,
    AuthenticatedRealm(realm): AuthenticatedRealm,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    extract::Json(request): extract::Json<LoginRequest>,
) -> RequestResult<LoginResponse> {
    request
        .validate()
        .map_err(|_| Json(LoginResponse::Invalid))?;

    let Ok(user) = state.user(&realm, &request.username).await else {
        debug!(username = %request.username, "User does not exist");
        record_attempt(&state, &realm, &request, peer, false);
        return Err(Json(LoginResponse::Denied));
    };

    if user
        .expiration
        .is_some_and(|expiration| expiration <= chrono::Utc::now().timestamp())
    {
        debug!(username = %request.username, "User account is expired");
        record_attempt(&state, &realm, &request, peer, false);
        return Err(Json(LoginResponse::Expired));
    }

    let totp_required = state.totp_required(&realm);

    // Clamp the requested token lifetime to the realm's maximum, which is also
    // the default when the client requests nothing.
    let max_lifetime = state.token_lifetime(&realm);
    let lifetime = request.lifetime.unwrap_or(max_lifetime).min(max_lifetime);

    let Ok(password) = state.password(&realm, request.username.clone()).await else {
        error!("Failed to get user password");
        return Err(Json(LoginResponse::Invalid));
    };

    let password = match password {
        Some(password) => password,
        None => {
            // First login: the config declared the user but nobody has set a
            // password yet. This is first-come-first-served, gated only by
            // possession of the realm certificate and the username.
            if !request.setup {
                return Ok(Json(LoginResponse::PasswordSetupRequired { totp_required }));
            }

            let stored = if totp_required {
                state
                    .new_password_with_totp(&realm, request.username.clone(), request.password.clone())
                    .await
            } else {
                state
                    .new_password(&realm, request.username.clone(), request.password.clone())
                    .await
            }
            .map_err(|e| {
                error!(error = %e, "Failed to store initial password");
                Json(LoginResponse::Invalid)
            })?;

            info!(username = %request.username, "Initial password set");
            match stored.totp_secret {
                Some(otpauth_url) => {
                    // The user still has to prove the enrollment by logging in
                    // with a code, which the client does right after this.
                    return Ok(Json(LoginResponse::TotpSetupRequired { otpauth_url }));
                }
                None => {
                    record_attempt(&state, &realm, &request, peer, true);
                    return mint(&state, &realm, user, lifetime);
                }
            }
        }
    };

    // Check password
    // TODO argon2
    if pbkdf2::verify(
        pbkdf2::PBKDF2_HMAC_SHA256,
        std::num::NonZero::new(password.iterations).unwrap(),
        &password.salt,
        request.password.0.as_bytes(),
        &password.hash,
    )
    .is_err()
    {
        debug!("Password check failed");
        record_attempt(&state, &realm, &request, peer, false);
        return Err(Json(LoginResponse::Denied));
    }

    // The password is verified before the TOTP code, since a pending
    // enrollment answers with the secret itself. Failing to read the pending
    // marker fails closed: the secret isn't shown again.
    let pending = password.totp_secret.is_some()
        && state
            .totp_pending(&realm, &request.username)
            .unwrap_or_else(|e| {
                warn!(error = %e, "Failed to read the TOTP enrollment state");
                false
            });
    match check_totp(&password, pending, request.totp_token.as_deref()) {
        Ok(TotpCheck::NotEnrolled) => {}
        Ok(TotpCheck::Passed) => {
            if pending {
                info!(username = %request.username, "TOTP enrollment confirmed");
                // Only the global stratum server can write the account; a local
                // stratum server lets the login through and the enrollment stays
                // pending until one lands there.
                if let Err(e) = state.confirm_totp(&realm, &request.username) {
                    warn!(error = %e, "Failed to record the TOTP enrollment");
                }
            }
        }
        Ok(TotpCheck::Pending(otpauth_url)) => {
            debug!(username = %request.username, "Repeating a pending TOTP enrollment");
            return Ok(Json(LoginResponse::TotpSetupRequired { otpauth_url }));
        }
        Ok(TotpCheck::Failed) => {
            debug!("TOTP check failed");
            record_attempt(&state, &realm, &request, peer, false);
            return Err(Json(LoginResponse::Denied));
        }
        Err(e) => {
            error!(error = %e, "Failed to parse stored TOTP secret");
            return Err(Json(LoginResponse::Invalid));
        }
    }

    // The account predates the config requiring TOTP, so enroll it now that the
    // password has been verified.
    if totp_required && password.totp_secret.is_none() {
        let enrolled = state.add_totp(&realm, password).await.map_err(|e| {
            error!(error = %e, "Failed to generate TOTP secret");
            Json(LoginResponse::Invalid)
        })?;
        return Ok(Json(LoginResponse::TotpSetupRequired {
            otpauth_url: enrolled
                .totp_secret
                .expect("add_totp always sets a secret"),
        }));
    }

    record_attempt(&state, &realm, &request, peer, true);
    mint(&state, &realm, user, lifetime)
}

/// What a login's TOTP code says about a user whose password checked out.
#[derive(Debug, PartialEq)]
enum TotpCheck {
    /// The account has no TOTP secret.
    NotEnrolled,
    /// The code is valid for the secret.
    Passed,
    /// No code was given for a secret no login has proved yet, so the
    /// enrollment is repeated with this otpauth URL.
    Pending(String),
    /// The code is missing or wrong.
    Failed,
}

/// `pending` is whether the secret still awaits its first valid code (see
/// [`TotpPendingData`](crate::user::server::TotpPendingData)).
fn check_totp(
    password: &PasswordData,
    pending: bool,
    token: Option<&str>,
) -> anyhow::Result<TotpCheck> {
    let Some(otpauth_url) = password.totp_secret.as_ref() else {
        return Ok(TotpCheck::NotEnrolled);
    };
    let totp = Totp::from_url(otpauth_url)?;

    Ok(match token.filter(|token| !token.is_empty()) {
        Some(token) if totp.check_current(token).is_some() => TotpCheck::Passed,
        // A wrong code is a denial even mid-enrollment, so the client can say
        // the code was wrong while it still shows the secret.
        Some(_) => TotpCheck::Failed,
        None if pending => TotpCheck::Pending(otpauth_url.clone()),
        None => TotpCheck::Failed,
    })
}

fn mint(
    state: &UserManager,
    realm: &RealmName,
    user: crate::user::UserData,
    lifetime: std::time::Duration,
) -> RequestResult<LoginResponse> {
    let claims = Claims {
        sub: user.username.clone(),
        exp: (SystemTime::now() + lifetime)
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs() as usize,
        perms: user.permissions,
        realm: realm.clone(),
    };

    info!(claims = ?claims, "Login succeeded");
    Ok(Json(LoginResponse::Ok(
        state
            .new_token(claims)
            .map_err(|_| Json(LoginResponse::Denied))?,
    )))
}

/// Record the attempt for the audit trail. Best-effort: a full audit log must
/// never be able to lock users out.
///
/// Failures also log a canonical `Authentication failure` line with the peer
/// address, which the shipped fail2ban filter matches (see `fail2ban/`).
fn record_attempt(
    state: &UserManager,
    realm: &RealmName,
    request: &LoginRequest,
    peer: SocketAddr,
    allowed: bool,
) {
    if !allowed {
        warn!(peer = %peer.ip(), username = %request.username, "Authentication failure");

        // The realm config decides whether the user hears about it too. A local
        // stratum server has no realm configs, so it defaults to notifying.
        if state
            .configs
            .get(realm)
            .is_none_or(|config| config.notify_login_failures)
        {
            sandpolis_instance::notification::notify(
                sandpolis_instance::notification::Notification::warn(
                    "Server",
                    format!("Login failure for {}", request.username),
                )
                .body(format!("A login attempt from {} failed", peer.ip())),
            );
        }
    }

    let result = || -> anyhow::Result<()> {
        let db = state.database.realm(realm.clone())?;
        // Attempts against this server are its own bookkeeping, not estate data.
        let rw = db.local_write()?;
        rw.insert(LoginAttemptData {
            timestamp: chrono::Utc::now().timestamp() as u64,
            username: request.username.clone(),
            source: Some(peer),
            allowed,
            ..Default::default()
        })?;
        rw.commit()?;
        Ok(())
    }();

    if let Err(e) = result {
        warn!(error = %e, "Failed to record login attempt");
    }
}

#[cfg(test)]
mod test_check_totp {
    use super::*;
    use totp_rs::{Builder, Secret};

    fn enrolled() -> (PasswordData, Totp) {
        let totp = Builder::new()
            .with_secret(Secret::default())
            .with_issuer(Some("Sandpolis"))
            .with_account_name("admin".to_string())
            .build()
            .unwrap();
        let password = PasswordData {
            totp_secret: Some(totp.to_url().unwrap()),
            ..Default::default()
        };
        (password, totp)
    }

    /// The secret is shown once, when it's generated. If the user never got it
    /// into an authenticator, logging in again without a code has to show it
    /// again — a denial here would lock the account out for good.
    #[test]
    fn pending_enrollment_is_repeated() {
        let (password, _) = enrolled();
        let url = password.totp_secret.clone().unwrap();

        assert_eq!(check_totp(&password, true, None).unwrap(), TotpCheck::Pending(url.clone()));
        assert_eq!(check_totp(&password, true, Some("")).unwrap(), TotpCheck::Pending(url));
    }

    /// Once a code has been accepted the secret is never shown again.
    #[test]
    fn enrolled_secret_requires_a_code() {
        let (password, _) = enrolled();
        assert_eq!(check_totp(&password, false, None).unwrap(), TotpCheck::Failed);
        assert_eq!(check_totp(&password, false, Some("")).unwrap(), TotpCheck::Failed);
    }

    #[test]
    fn valid_code_passes() {
        for pending in [false, true] {
            let (password, totp) = enrolled();
            let code = totp.generate_current().to_string();
            assert_eq!(check_totp(&password, pending, Some(&code)).unwrap(), TotpCheck::Passed);
        }
    }

    /// A wrong code is denied even mid-enrollment, so the client can say so
    /// while it keeps showing the secret.
    #[test]
    fn wrong_code_fails() {
        for pending in [false, true] {
            let (password, totp) = enrolled();
            let code = totp.generate_current().to_string();
            let wrong = format!("{:06}", (code.parse::<u32>().unwrap() + 1) % 1_000_000);
            assert_eq!(check_totp(&password, pending, Some(&wrong)).unwrap(), TotpCheck::Failed);
        }
    }

    #[test]
    fn no_secret_is_not_enrolled() {
        let password = PasswordData::default();
        assert_eq!(check_totp(&password, false, Some("123456")).unwrap(), TotpCheck::NotEnrolled);
    }
}
