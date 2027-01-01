//! The service that runs every configured integration.

use super::{Fact, Failure, IntegrationData, IntegrationDataKey, aws};
use crate::config::{AccountConfig, AccountManagerConfig, IntegrationConfig};
use crate::scrape::HttpFetcher;
use crate::{AccountData, AccountId};
use anyhow::Result;
use chrono::{DateTime, Utc};
use sandpolis_instance::LayerName;
use sandpolis_instance::database::{DataScope, RealmDatabase};
use sandpolis_instance::notification::{Notification, notify};
use sandpolis_instance::service::{Service, ServiceReport, ServiceSchedule};
use serde::de::DeserializeOwned;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// How often the accounts are looked over for one whose data is due. Also how
/// soon a service that was down is tried again.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// What the framework has to know about an integration.
pub struct IntegrationInfo {
    /// The service's name, as shown to the user.
    pub service: &'static str,

    /// The day (`YYYY-MM-DD`) the integration was last held against the
    /// service's documentation. Goes into the notification when it stops
    /// understanding the service, and tells whoever maintains it which changes
    /// are news.
    pub verified: &'static str,

    /// How long data stays fresh. Some services charge for each request, and
    /// few have anything new every hour.
    pub refresh_after: Duration,
}

impl IntegrationConfig {
    fn info(&self) -> &'static IntegrationInfo {
        match self {
            Self::Aws(_) => &aws::INFO,
        }
    }

    /// Read everything the integration can from the service.
    async fn fetch(&self, http: &HttpFetcher, now: DateTime<Utc>) -> Result<Vec<Fact>, Failure> {
        match self {
            Self::Aws(config) => aws::fetch(config, http, now).await,
        }
    }
}

/// Parse a service's answer. One that doesn't parse means the service changed.
pub(super) fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, Failure> {
    serde_json::from_slice(body).map_err(|e| Failure::Drifted(e.to_string()))
}

/// Reads data about the accounts that have an integration.
pub struct IntegrationService {
    realm: RealmDatabase,
    http: HttpFetcher,
    accounts: Vec<AccountConfig>,
    /// A failure from before this is tried again right away: the server was
    /// likely restarted to apply a config that fixes it.
    started_at: i64,
}

impl IntegrationService {
    pub fn new(realm: RealmDatabase, config: &AccountManagerConfig) -> Result<Self> {
        Ok(Self {
            realm,
            http: HttpFetcher::for_api(&config.scrape)?,
            accounts: config.accounts.clone(),
            started_at: Utc::now().timestamp_millis(),
        })
    }
}

impl Service for IntegrationService {
    fn name(&self) -> &'static str {
        "integration"
    }

    fn layer(&self) -> LayerName {
        LayerName::from("Account")
    }

    fn description(&self) -> &'static str {
        "Reads data about accounts from the services they're on"
    }

    fn schedule(&self) -> ServiceSchedule {
        ServiceSchedule::every(SWEEP_INTERVAL)
    }

    async fn run(&self, cancel: CancellationToken) -> Result<ServiceReport> {
        let mut report = ServiceReport::default();
        for (account, integration) in configured(&self.realm, &self.accounts)? {
            if cancel.is_cancelled() {
                break;
            }

            let info = integration.info();
            let now = Utc::now();
            let previous = stored(&self.realm, account.account_id)?;
            if !is_due(
                previous.as_ref(),
                info,
                self.started_at,
                now.timestamp_millis(),
            ) {
                continue;
            }
            report.scanned += 1;

            let outcome = integration.fetch(&self.http, now).await;
            match &outcome {
                Ok(_) => report.updated += 1,
                Err(failure) => {
                    report.failed += 1;
                    warn!(
                        account = account.identity(),
                        service = info.service,
                        ?failure,
                        "Failed to read account data"
                    );
                    if is_news(failure, previous.as_ref()) {
                        notify(notification(failure, info, &account));
                    }
                }
            }
            store(&self.realm, account.account_id, info, outcome)?;
        }
        Ok(report)
    }
}

/// Every stored account the config has an integration for.
fn configured<'a>(
    realm: &RealmDatabase,
    accounts: &'a [AccountConfig],
) -> Result<Vec<(AccountData, &'a IntegrationConfig)>> {
    let r = realm.r_transaction()?;
    let stored: Vec<AccountData> = r
        .scan()
        .primary::<AccountData>()?
        .all()?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    Ok(stored
        .into_iter()
        .filter_map(|account| {
            let integration = accounts
                .iter()
                .filter(|config| config.identity_key() == account.identity_key())
                .find_map(|config| config.integration.as_ref())?;
            Some((account, integration))
        })
        .collect())
}

fn stored(realm: &RealmDatabase, account_id: AccountId) -> Result<Option<IntegrationData>> {
    let r = realm.r_transaction()?;
    Ok(r.get()
        .secondary(IntegrationDataKey::account_id, account_id)?)
}

/// Whether to ask the service now. All times are in milliseconds since the Unix
/// epoch.
fn is_due(
    row: Option<&IntegrationData>,
    info: &IntegrationInfo,
    started_at: i64,
    now: i64,
) -> bool {
    let Some(row) = row.filter(|row| row.service == info.service) else {
        return true;
    };
    match row.failure {
        Some(Failure::Unavailable(_)) => true,
        // Asking again may cost money, and gets the same answer until somebody
        // does something about it.
        Some(_) if row.attempted_at < started_at => true,
        _ => row.attempted_at + info.refresh_after.as_millis() as i64 <= now,
    }
}

/// Whether the user should hear about a failure: it takes them to fix it, and
/// they weren't told already.
fn is_news(failure: &Failure, previous: Option<&IntegrationData>) -> bool {
    let known = previous.and_then(|row| row.failure.as_ref());
    match failure {
        Failure::Unavailable(_) => false,
        Failure::Rejected(_) => !matches!(known, Some(Failure::Rejected(_))),
        Failure::Drifted(_) => !matches!(known, Some(Failure::Drifted(_))),
    }
}

fn notification(failure: &Failure, info: &IntegrationInfo, account: &AccountData) -> Notification {
    let title = failure.headline(info.service);
    let body = format!("{}: {}", account.identity(), failure.detail());
    match failure {
        Failure::Drifted(_) => Notification::warn("Account", title).body(format!(
            "{body}. It was last checked against {}'s API on {}.",
            info.service, info.verified
        )),
        _ => Notification::error("Account", title).body(body),
    }
}

/// Write the outcome of an attempt. A failed one leaves the data from the last
/// successful one in place.
fn store(
    realm: &RealmDatabase,
    account_id: AccountId,
    info: &IntegrationInfo,
    outcome: Result<Vec<Fact>, Failure>,
) -> Result<()> {
    let rw = realm.write(DataScope::Global)?;

    // It may have been deleted while the service was answering.
    let account: Option<AccountData> = rw
        .get()
        .secondary(crate::AccountDataKey::account_id, account_id)?;
    if account.is_none() {
        debug!(%account_id, "Dropping the data of an account that is gone");
        return Ok(());
    }

    let previous: Option<IntegrationData> = rw
        .get()
        .secondary(IntegrationDataKey::account_id, account_id)?;
    let exists = previous.is_some();
    let mut row = previous.unwrap_or_default();
    if row.service != info.service {
        row.facts.clear();
        row.fetched_at = None;
    }

    row.account_id = account_id;
    row.service = info.service.to_string();
    row.attempted_at = Utc::now().timestamp_millis();
    match outcome {
        Ok(facts) => {
            row.facts = facts;
            row.fetched_at = Some(row.attempted_at);
            row.failure = None;
        }
        Err(failure) => row.failure = Some(failure),
    }

    if exists {
        // A client that has the row only takes a newer revision of it.
        row._revision = row._revision + 1;
        rw.upsert(row)?;
    } else {
        rw.insert(row)?;
    }
    rw.commit()?;
    Ok(())
}

/// Remove what was read for accounts whose integration was taken out of the
/// config. Only for the global stratum server: the others have no config to go
/// by, and no say over these rows.
pub(crate) fn forget_unconfigured(realm: &RealmDatabase, accounts: &[AccountConfig]) -> Result<()> {
    let keep: Vec<AccountId> = configured(realm, accounts)?
        .into_iter()
        .map(|(account, _)| account.account_id)
        .collect();

    let rw = realm.write(DataScope::Global)?;
    let rows: Vec<IntegrationData> = rw
        .scan()
        .primary::<IntegrationData>()?
        .all()?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for row in rows.into_iter().filter(|r| !keep.contains(&r.account_id)) {
        rw.remove(row)?;
    }
    rw.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AwsConfig;
    use crate::integration::Bill;
    use roniker::Secret;
    use sandpolis_instance::database::DatabaseManager;
    use sandpolis_instance::realm::RealmName;
    use sandpolis_instance::test_db;

    const INFO: IntegrationInfo = IntegrationInfo {
        service: "Example",
        verified: "2026-12-31",
        refresh_after: Duration::from_secs(60),
    };

    fn realm() -> Result<RealmDatabase> {
        let db: DatabaseManager = test_db!(AccountData, IntegrationData);
        db.realm(RealmName::default())
    }

    fn add_account(realm: &RealmDatabase, username: &str) -> Result<AccountId> {
        let account = AccountData {
            domain: "example.com".into(),
            username: Some(username.into()),
            ..Default::default()
        };
        let account_id = account.account_id;
        let rw = realm.write(DataScope::Global)?;
        rw.insert(account)?;
        rw.commit()?;
        Ok(account_id)
    }

    fn config(username: &str, integrated: bool) -> AccountConfig {
        AccountConfig {
            domain: "example.com".into(),
            username: Some(username.into()),
            email: None,
            integration: integrated.then(|| {
                IntegrationConfig::Aws(AwsConfig {
                    access_key_id: Secret::new("AKIDEXAMPLE".into()),
                    secret_access_key: Secret::new("secret".into()),
                })
            }),
        }
    }

    fn facts(currency: &str) -> Vec<Fact> {
        vec![Fact::Bill(Bill {
            currency: currency.into(),
            months: vec![],
        })]
    }

    #[test]
    fn a_failure_keeps_the_last_good_data() -> Result<()> {
        let realm = realm()?;
        let account = add_account(&realm, "alice")?;

        store(&realm, account, &INFO, Ok(facts("USD")))?;
        let good = stored(&realm, account)?.expect("stored");
        assert_eq!(good.failure, None);
        assert!(good.fetched_at.is_some());

        let failure = Failure::Drifted("no such field".into());
        store(&realm, account, &INFO, Err(failure.clone()))?;
        let failed = stored(&realm, account)?.expect("stored");
        assert_eq!(failed.facts, facts("USD"));
        assert_eq!(failed.fetched_at, good.fetched_at);
        assert_eq!(failed.failure, Some(failure.clone()));
        assert!(failed._revision > good._revision);

        store(&realm, account, &INFO, Ok(facts("EUR")))?;
        let recovered = stored(&realm, account)?.expect("stored");
        assert_eq!(recovered.facts, facts("EUR"));
        assert_eq!(recovered.failure, None);

        // Another service's data says nothing about this one.
        let other = IntegrationInfo {
            service: "Other",
            ..INFO
        };
        store(&realm, account, &other, Err(failure))?;
        let switched = stored(&realm, account)?.expect("stored");
        assert_eq!(switched.facts, vec![]);
        assert_eq!(switched.fetched_at, None);
        Ok(())
    }

    #[test]
    fn nothing_is_stored_for_a_deleted_account() -> Result<()> {
        let realm = realm()?;
        let gone = AccountId::random();
        store(&realm, gone, &INFO, Ok(facts("USD")))?;
        assert_eq!(stored(&realm, gone)?, None);
        Ok(())
    }

    /// Services charge for requests, so none is made before it's called for.
    #[test]
    fn asks_only_when_due() {
        let row = |attempted_at, failure| IntegrationData {
            service: INFO.service.into(),
            attempted_at,
            failure,
            ..Default::default()
        };
        let started_at = 1_000_000;
        let due = |row: &IntegrationData, now| is_due(Some(row), &INFO, started_at, now);

        assert!(is_due(None, &INFO, started_at, started_at));

        // Good data is left alone until it's stale, across restarts too.
        let good = row(started_at - 1, None);
        assert!(!due(&good, started_at));
        assert!(due(&good, started_at + 60_000));

        for failure in [
            Failure::Rejected(String::new()),
            Failure::Drifted(String::new()),
        ] {
            // Tried again after a restart, which may have brought a new key or a
            // new version, and then not before its time.
            assert!(due(&row(started_at - 1, Some(failure.clone())), started_at));
            assert!(!due(&row(started_at, Some(failure)), started_at + 1));
        }

        let down = row(started_at, Some(Failure::Unavailable(String::new())));
        assert!(due(&down, started_at + 1));

        let other = IntegrationData {
            service: "Other".into(),
            ..good
        };
        assert!(due(&other, started_at));
    }

    #[test]
    fn tells_the_user_once() {
        let rejected = Failure::Rejected("bad key".into());
        let drifted = Failure::Drifted("no such field".into());
        let down = Failure::Unavailable("timed out".into());
        let after = |failure: &Failure| IntegrationData {
            failure: Some(failure.clone()),
            ..Default::default()
        };

        assert!(is_news(&rejected, None));
        assert!(!is_news(&rejected, Some(&after(&rejected))));
        assert!(is_news(&drifted, Some(&after(&rejected))));
        assert!(!is_news(&drifted, Some(&after(&drifted))));
        assert!(!is_news(&down, None));
    }

    /// Accounts are matched the way the config is imported: whatever the case
    /// and the space around them.
    #[test]
    fn only_configured_accounts_are_read_and_kept() -> Result<()> {
        let realm = realm()?;
        let alice = add_account(&realm, "alice")?;
        let bob = add_account(&realm, "bob")?;
        let accounts = [config(" Alice ", true), config("bob", false)];

        let found: Vec<_> = configured(&realm, &accounts)?
            .into_iter()
            .map(|(account, _)| account.account_id)
            .collect();
        assert_eq!(found, vec![alice]);

        store(&realm, alice, &INFO, Ok(facts("USD")))?;
        store(&realm, bob, &INFO, Ok(facts("USD")))?;
        forget_unconfigured(&realm, &accounts)?;
        assert!(stored(&realm, alice)?.is_some());
        assert!(stored(&realm, bob)?.is_none());
        Ok(())
    }
}
