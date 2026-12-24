//! Showing a TOTP secret to whoever is enrolling an authenticator.

/// The secret in an otpauth URL, grouped in fours the way authenticator apps
/// take it for manual entry. `None` if the URL carries no secret.
pub fn grouped_secret(otpauth_url: &str) -> Option<String> {
    let (_, query) = otpauth_url.split_once('?')?;
    let secret: Vec<char> = query
        .split('&')
        .find_map(|param| param.strip_prefix("secret="))?
        .chars()
        .collect();

    let groups: Vec<String> = secret
        .chunks(4)
        .map(|group| group.iter().collect())
        .collect();
    (!groups.is_empty()).then(|| groups.join(" "))
}

#[cfg(test)]
mod tests {
    use super::grouped_secret;

    #[test]
    fn the_secret_is_grouped_whole() {
        assert_eq!(
            grouped_secret("otpauth://totp/a?issuer=Sandpolis&secret=Z7SFH6T3AZ").as_deref(),
            Some("Z7SF H6T3 AZ")
        );
        assert_eq!(grouped_secret("otpauth://totp/a?issuer=Sandpolis"), None);
        assert_eq!(grouped_secret("otpauth://totp/a?secret="), None);
        assert_eq!(grouped_secret("otpauth://totp/a"), None);
    }
}
