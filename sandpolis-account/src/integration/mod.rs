//! Reading data about an account from the service it's on.
//!
//! An account with an [`IntegrationConfig`](crate::config::IntegrationConfig)
//! in the realm config has its data read from the service's API by the server,
//! and stored as an [`IntegrationData`] row, which clients show on the
//! account's node.
//!
//! # Adding a service
//!
//! A service is one module here, with an `INFO` ([`IntegrationInfo`]) and a
//! `fetch` that returns [`Fact`]s, plus a variant of `IntegrationConfig`. The
//! compiler points at the two `match`es that tie them together. Scheduling,
//! storing, replicating, notifying and showing the result are all done here,
//! for every service alike. `.agents/skills/account-integration/SKILL.md` has
//! the whole procedure, as a prompt for a coding agent.
//!
//! # When a service changes
//!
//! Services change their APIs without asking, so that is a [`Failure`] of its
//! own: an integration reports an answer it doesn't understand as
//! [`Drifted`](Failure::Drifted) rather than guessing at it. The user is told
//! that it's the integration that needs work and not their credentials, and
//! the last good data stays up, with its date.

use crate::AccountId;
use chrono::{DateTime, NaiveDate};
use native_db::*;
use native_model::Model;
use sandpolis_macros::data;
use serde::{Deserialize, Serialize};
use std::fmt;

#[cfg(feature = "server")]
mod aws;
#[cfg(feature = "server")]
mod service;
#[cfg(all(test, feature = "server"))]
mod testing;

#[cfg(feature = "server")]
pub(crate) use service::forget_unconfigured;
#[cfg(feature = "server")]
pub use service::{IntegrationInfo, IntegrationService};

/// What an account's integration last read from the service.
#[data]
#[derive(Default)]
pub struct IntegrationData {
    #[secondary_key(unique)]
    pub account_id: AccountId,

    /// The service's name, like "AWS".
    pub service: String,

    /// What the last successful attempt read. A failed one leaves it alone.
    pub facts: Vec<Fact>,

    /// When `facts` was read, in milliseconds since the Unix epoch.
    pub fetched_at: Option<i64>,

    /// When the last attempt happened, successful or not.
    pub attempted_at: i64,

    /// Why the last attempt failed. `None` means `facts` is current.
    pub failure: Option<Failure>,
}

inventory::submit! {
    sandpolis_instance::database::sync::SyncRegistration(|r| r.register::<IntegrationData>())
}

/// Something a service can tell us about an account.
///
/// These are kinds of data and not services: two services that bill their users
/// both report a [`Bill`], and a client shows either the same way.
///
/// Rows are stored in a format that identifies a variant by its position and a
/// field by its order. Add new variants at the end, and don't change the fields
/// of an existing one.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Fact {
    Bill(Bill),
}

/// What the account costs.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Bill {
    /// ISO 4217 code, like "USD".
    pub currency: String,

    /// Newest first.
    pub months: Vec<BillMonth>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BillMonth {
    /// The first day of the month.
    pub month: NaiveDate,

    /// Whether the month wasn't over yet when this was read.
    pub in_progress: bool,

    /// What the total is made up of, by the service's own names for it. Largest
    /// first.
    pub items: Vec<(String, f64)>,
}

/// Why data couldn't be read from a service. Each calls for something different
/// from the user.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The service understood the request and refused it: the credentials are
    /// wrong or lack a permission, or the account doesn't have the feature. The
    /// user has to change something.
    Rejected(String),

    /// The service couldn't be reached, or can't answer right now. This goes
    /// away by itself.
    Unavailable(String),

    /// The service answered with something the integration doesn't understand,
    /// or no longer understands the request. The integration has to be updated.
    Drifted(String),
}

/// How many of a month's items are listed before the rest are lumped together.
const MAX_ITEMS: usize = 8;

/// An amount as written on a bill. Rounding first keeps a tiny credit from
/// being written as "-0.00".
fn amount(value: f64) -> String {
    format!("{:.2}", (value * 100.0).round() / 100.0 + 0.0)
}

impl BillMonth {
    pub fn total(&self) -> f64 {
        self.items.iter().map(|(_, cost)| cost).sum()
    }

    /// The month and its total, in one line.
    fn summary(&self, currency: &str) -> String {
        format!(
            "{}{}: {} {currency}",
            self.month.format("%B %Y"),
            if self.in_progress { " so far" } else { "" },
            amount(self.total()),
        )
    }
}

impl fmt::Display for Bill {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, month) in self.months.iter().enumerate() {
            if index > 0 {
                writeln!(f)?;
            }
            write!(f, "{}", month.summary(&self.currency))?;

            // Services list what was used for free too, and there can be a lot
            // of that.
            let charged: Vec<_> = month
                .items
                .iter()
                .filter(|(_, cost)| cost.abs() >= 0.005)
                .collect();
            let (listed, rest) = charged.split_at(charged.len().min(MAX_ITEMS));
            for (name, cost) in listed {
                write!(f, "\n  {name}: {}", amount(*cost))?;
            }
            if !rest.is_empty() {
                let cost = rest.iter().map(|(_, cost)| cost).sum();
                write!(f, "\n  {} more: {}", rest.len(), amount(cost))?;
            }
        }
        Ok(())
    }
}

impl fmt::Display for Fact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bill(bill) => bill.fmt(f),
        }
    }
}

impl Fact {
    /// The one line of this to show where there's no room for more.
    fn summary(&self) -> Option<String> {
        match self {
            Self::Bill(bill) => Some(bill.months.first()?.summary(&bill.currency)),
        }
    }
}

impl Failure {
    /// What happened, in one line that names the service.
    fn headline(&self, service: &str) -> String {
        match self {
            Self::Rejected(_) => format!("{service} refused the request"),
            Self::Unavailable(_) => format!("{service} can't be reached"),
            Self::Drifted(_) => format!("The {service} integration needs an update"),
        }
    }

    fn detail(&self) -> &str {
        match self {
            Self::Rejected(detail) | Self::Unavailable(detail) | Self::Drifted(detail) => detail,
        }
    }
}

impl IntegrationData {
    /// What to show where there's only room for a line or so.
    pub fn summary(&self) -> String {
        let mut lines: Vec<String> = self.facts.iter().filter_map(Fact::summary).collect();
        // An outage passes, and the data is still from today or so.
        if let Some(failure @ (Failure::Rejected(_) | Failure::Drifted(_))) = &self.failure {
            lines.push(failure.headline(&self.service));
        }
        lines.join("\n")
    }
}

impl fmt::Display for IntegrationData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(failure) = &self.failure {
            write!(
                f,
                "{}: {}",
                failure.headline(&self.service),
                failure.detail()
            )?;
        }

        let Some(fetched_at) = self.fetched_at.and_then(DateTime::from_timestamp_millis) else {
            return Ok(());
        };
        if self.failure.is_some() {
            writeln!(f)?;
        }
        write!(
            f,
            "From {} on {}",
            self.service,
            fetched_at.format("%Y-%m-%d %H:%M UTC")
        )?;
        for fact in &self.facts {
            write!(f, "\n{fact}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn month(month: u32, in_progress: bool, items: &[(&str, f64)]) -> BillMonth {
        BillMonth {
            month: NaiveDate::from_ymd_opt(2026, month, 1).unwrap(),
            in_progress,
            items: items.iter().map(|(n, c)| (n.to_string(), *c)).collect(),
        }
    }

    fn row(facts: Vec<Fact>, failure: Option<Failure>) -> IntegrationData {
        IntegrationData {
            service: "AWS".into(),
            fetched_at: (!facts.is_empty()).then_some(1_798_700_400_000),
            facts,
            failure,
            ..Default::default()
        }
    }

    #[test]
    fn shows_a_bill() {
        let bill = Fact::Bill(Bill {
            currency: "USD".into(),
            months: vec![
                month(
                    12,
                    true,
                    &[
                        ("EC2", 8.004),
                        ("S3", 1.5),
                        ("Lambda", 0.0),
                        ("Tax", -0.001),
                    ],
                ),
                month(11, false, &[("EC2", 20.0)]),
            ],
        });
        let row = row(vec![bill], None);

        assert_eq!(row.summary(), "December 2026 so far: 9.50 USD");
        assert_eq!(
            row.to_string(),
            "From AWS on 2026-12-31 07:00 UTC\n\
             December 2026 so far: 9.50 USD\n  EC2: 8.00\n  S3: 1.50\n\
             November 2026: 20.00 USD\n  EC2: 20.00"
        );
    }

    /// A long bill doesn't grow the panel without end, and what isn't listed is
    /// still accounted for.
    #[test]
    fn lumps_small_items_together() {
        let items: Vec<(String, f64)> = (0..MAX_ITEMS + 2)
            .map(|i| (format!("item{i}"), 1.0))
            .collect();
        let bill = Bill {
            currency: "USD".into(),
            months: vec![BillMonth {
                items,
                ..month(12, true, &[])
            }],
        };
        let shown = bill.to_string();
        assert!(
            shown.ends_with("\n  item7: 1.00\n  2 more: 2.00"),
            "{shown}"
        );
    }

    #[test]
    fn a_credit_under_a_cent_is_zero() {
        assert_eq!(amount(-0.001), "0.00");
        assert_eq!(amount(-1.239), "-1.24");
    }

    /// The last good data stays up next to what went wrong since.
    #[test]
    fn shows_a_failure_with_the_data_it_left() {
        let bill = Fact::Bill(Bill {
            currency: "USD".into(),
            months: vec![month(12, true, &[])],
        });
        let drifted = Some(Failure::Drifted("missing field `Groups`".into()));
        let row_with_data = row(vec![bill.clone()], drifted.clone());
        assert_eq!(
            row_with_data.summary(),
            "December 2026 so far: 0.00 USD\nThe AWS integration needs an update"
        );
        assert_eq!(
            row_with_data.to_string(),
            "The AWS integration needs an update: missing field `Groups`\n\
             From AWS on 2026-12-31 07:00 UTC\n\
             December 2026 so far: 0.00 USD"
        );

        assert_eq!(
            row(vec![], drifted).to_string(),
            "The AWS integration needs an update: missing field `Groups`"
        );

        // An outage isn't worth a line on a collapsed panel.
        let down = Some(Failure::Unavailable("timed out".into()));
        assert_eq!(
            row(vec![bill], down).summary(),
            "December 2026 so far: 0.00 USD"
        );
    }
}
