//! AWS: what the account cost this month so far and last month, by AWS service.
//!
//! - The request, and its answer:
//!   <https://docs.aws.amazon.com/aws-cost-management/latest/APIReference/API_GetCostAndUsage.html>
//! - Errors every action can answer with:
//!   <https://docs.aws.amazon.com/aws-cost-management/latest/APIReference/CommonErrors.html>
//! - Signing requests:
//!   <https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_sigv-create-signed-request.html>
//! - Price, $0.01 per request:
//!   <https://aws.amazon.com/aws-cost-management/aws-cost-explorer/pricing/>
//!
//! Cost Explorer has to be enabled once in the AWS console, and its data is
//! refreshed about once a day.

use super::service::{IntegrationInfo, parse};
use super::{Bill, BillMonth, Fact, Failure};
use crate::config::AwsConfig;
use crate::scrape::HttpFetcher;
use aws_lc_rs::{digest, hmac};
use chrono::{DateTime, Datelike, Days, Months, NaiveDate, Utc};
use reqwest::StatusCode;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::time::Duration;

pub const INFO: IntegrationInfo = IntegrationInfo {
    service: "AWS",
    verified: "2026-12-31",
    refresh_after: Duration::from_secs(24 * 60 * 60),
};

/// Cost Explorer has this one endpoint for every region.
const ENDPOINT: &str = "https://ce.us-east-1.amazonaws.com";
const REGION: &str = "us-east-1";

/// Each page is charged as a request, so a service that never stops handing out
/// tokens shouldn't be followed forever. Two months take one page.
const MAX_PAGES: usize = 5;

pub async fn fetch(
    config: &AwsConfig,
    http: &HttpFetcher,
    now: DateTime<Utc>,
) -> Result<Vec<Fact>, Failure> {
    fetch_from(ENDPOINT, config, http, now).await
}

async fn fetch_from(
    endpoint: &str,
    config: &AwsConfig,
    http: &HttpFetcher,
    now: DateTime<Utc>,
) -> Result<Vec<Fact>, Failure> {
    let mut results = Vec::new();
    let mut token = None;
    for _ in 0..MAX_PAGES {
        let page = get_cost_and_usage(endpoint, config, http, now, token).await?;
        results.extend(page.results_by_time);
        token = page.next_page_token;
        if token.is_none() {
            return Ok(vec![Fact::Bill(bill(results, now.date_naive())?)]);
        }
    }
    Err(Failure::Drifted(format!(
        "the bill takes more than {MAX_PAGES} requests to read"
    )))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Page {
    results_by_time: Vec<ResultByTime>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ResultByTime {
    time_period: TimePeriod,
    groups: Vec<Group>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TimePeriod {
    start: NaiveDate,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Group {
    keys: Vec<String>,
    metrics: Metrics,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Metrics {
    unblended_cost: Metric,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Metric {
    amount: String,
    unit: String,
}

fn first_of_month(day: NaiveDate) -> NaiveDate {
    day.with_day(1).expect("every month has a first day")
}

async fn get_cost_and_usage(
    endpoint: &str,
    config: &AwsConfig,
    http: &HttpFetcher,
    now: DateTime<Utc>,
    token: Option<String>,
) -> Result<Page, Failure> {
    let today = now.date_naive();
    let mut request = serde_json::json!({
        "TimePeriod": {
            "Start": first_of_month(today) - Months::new(1),
            // Exclusive, so this takes in today.
            "End": today + Days::new(1),
        },
        "Granularity": "MONTHLY",
        // What the invoice adds up.
        "Metrics": ["UnblendedCost"],
        "GroupBy": [{ "Type": "DIMENSION", "Key": "SERVICE" }],
    });
    if let Some(token) = token {
        request["NextPageToken"] = token.into();
    }
    let body = request.to_string();

    let date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let host = endpoint
        .split_once("://")
        .map_or(endpoint, |(_, host)| host);
    let headers = [
        ("content-type", "application/x-amz-json-1.1"),
        ("host", host),
        ("x-amz-date", &date),
        ("x-amz-target", "AWSInsightsIndexService.GetCostAndUsage"),
    ];
    let authorization = authorize(config, "ce", &date, &headers, body.as_bytes());

    let (status, body) = http
        .call(|client| {
            headers
                .iter()
                .fold(client.post(endpoint), |request, (name, value)| {
                    request.header(*name, *value)
                })
                .header("authorization", authorization)
                .body(body)
        })
        .await
        .map_err(|e| Failure::Unavailable(format!("{e:#}")))?;

    if status == StatusCode::OK {
        parse(&body)
    } else {
        Err(failure(status, &body))
    }
}

/// What an answer other than success means.
fn failure(status: StatusCode, body: &[u8]) -> Failure {
    #[derive(Deserialize)]
    struct Error {
        #[serde(rename = "__type")]
        code: String,
        #[serde(alias = "Message")]
        message: Option<String>,
    }

    let Ok(error) = parse::<Error>(body) else {
        let message = format!("it answered {status}");
        return if status.is_server_error() {
            Failure::Unavailable(message)
        } else {
            Failure::Drifted(message)
        };
    };

    // The code can come with a namespace, as in `com.amazon.coral#Code`.
    let code = error.code.rsplit('#').next().unwrap_or_default();
    let message = match error.message {
        Some(message) => format!("{message} ({code})"),
        None => code.to_string(),
    };
    match code {
        "AccessDeniedException"
        | "ExpiredTokenException"
        | "IncompleteSignature"
        | "InvalidSignatureException"
        | "NotAuthorized"
        | "OptInRequired"
        | "UnrecognizedClientException"
        // Cost Explorer has nothing on the account, as in the day after it's
        // enabled. That can last, and asking costs the same.
        | "DataUnavailableException" => Failure::Rejected(message),
        "LimitExceededException"
        | "RequestAbortedException"
        | "RequestTimeoutException"
        | "ThrottlingException" => Failure::Unavailable(message),
        _ if status.is_server_error() => Failure::Unavailable(message),
        _ => Failure::Drifted(message),
    }
}

/// Put the pages of an answer together. A month can be spread over several.
fn bill(results: Vec<ResultByTime>, today: NaiveDate) -> Result<Bill, Failure> {
    let this_month = first_of_month(today);
    let mut currency: Option<String> = None;
    let mut months: BTreeMap<NaiveDate, Vec<(String, f64)>> = BTreeMap::new();

    for result in results {
        let items = months.entry(result.time_period.start).or_default();
        for group in result.groups {
            let Metric { amount, unit } = group.metrics.unblended_cost;
            let cost: f64 = amount
                .parse()
                .map_err(|_| Failure::Drifted(format!("{amount:?} isn't an amount")))?;
            if currency.get_or_insert_with(|| unit.clone()) != &unit {
                return Err(Failure::Drifted("the bill is in several currencies".into()));
            }
            items.push((group.keys.join(", "), cost));
        }
    }

    if months.is_empty() {
        return Err(Failure::Drifted("the bill covers no months".into()));
    }

    Ok(Bill {
        // Without any charges there's nothing that says.
        currency: currency.unwrap_or_else(|| "USD".into()),
        months: months
            .into_iter()
            .rev()
            .map(|(month, mut items)| {
                items.sort_by(|(_, a), (_, b)| b.total_cmp(a));
                BillMonth {
                    month,
                    in_progress: month == this_month,
                    items,
                }
            })
            .collect(),
    })
}

/// The `Authorization` header (Signature Version 4) of a POST to `/`.
///
/// `headers` are all of the request's that get signed: lowercase, in
/// alphabetical order, and including `host` and `x-amz-date`.
fn authorize(
    config: &AwsConfig,
    service: &str,
    date: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> String {
    let sha256 = |data: &[u8]| hex(digest::digest(&digest::SHA256, data).as_ref());
    let hmac = |key: &[u8], data: &str| {
        hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes())
    };

    let canonical_headers: String = headers
        .iter()
        .map(|(name, value)| format!("{name}:{value}\n"))
        .collect();
    let signed_headers = headers
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(";");
    let canonical_request = format!(
        "POST\n/\n\n{canonical_headers}\n{signed_headers}\n{}",
        sha256(body)
    );

    let day = &date[..8];
    let scope = format!("{day}/{REGION}/{service}/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
        sha256(canonical_request.as_bytes())
    );

    let secret = format!("AWS4{}", config.secret_access_key.expose());
    let key = [day, REGION, service, "aws4_request"]
        .iter()
        .fold(secret.into_bytes(), |key, part| {
            hmac(&key, part).as_ref().to_vec()
        });

    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={}",
        config.access_key_id.expose(),
        hex(hmac(&key, &to_sign).as_ref())
    )
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests;
