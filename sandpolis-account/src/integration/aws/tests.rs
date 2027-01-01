use super::*;
use crate::config::ScrapeConfig;
use crate::integration::testing::serve;
use anyhow::Result;
use chrono::TimeZone;
use roniker::Secret;

/// Put together from the sample response in the documentation of
/// `GetCostAndUsage`.
const ANSWER: &str = include_str!("cost_and_usage.json");

/// The key AWS uses in its own examples.
fn config() -> AwsConfig {
    AwsConfig {
        access_key_id: Secret::new("AKIDEXAMPLE".into()),
        secret_access_key: Secret::new("wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into()),
    }
}

/// Run a fetch on the last day of 2026 against the given answers, returning the
/// requests it made too.
async fn fetch_with(answers: &[(u16, &str)]) -> Result<(Result<Vec<Fact>, Failure>, Vec<String>)> {
    let answers = answers.iter().map(|(s, b)| (*s, b.to_string())).collect();
    let (url, requests) = serve(answers).await;
    let http = HttpFetcher::for_api(&ScrapeConfig::default())?;
    let now = Utc.with_ymd_and_hms(2026, 12, 31, 20, 0, 0).unwrap();
    let outcome = fetch_from(&url, &config(), &http, now).await;
    Ok((outcome, requests.await?))
}

/// `post-x-www-form-urlencoded` of AWS's signing test suite:
/// <https://github.com/awslabs/aws-c-auth/tree/main/tests/aws-signing-test-suite/v4>
#[test]
fn signs_like_the_test_suite() {
    let authorization = authorize(
        &config(),
        "service",
        "20150830T123600Z",
        &[
            ("content-length", "13"),
            ("content-type", "application/x-www-form-urlencoded"),
            ("host", "example.amazonaws.com"),
            (
                "x-amz-content-sha256",
                "9095672bbd1f56dfc5b65f3e153adc8731a4a654192329106275f4c7b24d0b6e",
            ),
            ("x-amz-date", "20150830T123600Z"),
        ],
        b"Param1=value1",
    );
    assert_eq!(
        authorization,
        "AWS4-HMAC-SHA256 \
         Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
         SignedHeaders=content-length;content-type;host;x-amz-content-sha256;x-amz-date, \
         Signature=d3875051da38690788ef43de4db0d8f280229d82040bfac253562e56c3f20e0b"
    );
}

#[tokio::test]
async fn reads_this_month_and_last() -> Result<()> {
    let (outcome, requests) = fetch_with(&[(200, ANSWER)]).await?;
    let [Fact::Bill(bill)] = &outcome.expect("the answer is understood")[..] else {
        panic!("expected one bill");
    };

    assert_eq!(
        bill.to_string(),
        "December 2026 so far: 12.63 USD\n  \
         Amazon Elastic Compute Cloud - Compute: 12.50\n  \
         Amazon Simple Storage Service: 0.13\n\
         November 2026: 39.16 USD\n  \
         Amazon Simple Storage Service: 39.16"
    );

    let (head, body) = requests[0].split_once("\r\n\r\n").expect("a body");
    assert!(head.contains("x-amz-target: AWSInsightsIndexService.GetCostAndUsage"));
    let body: serde_json::Value = serde_json::from_str(body)?;
    assert_eq!(
        body["TimePeriod"],
        serde_json::json!({ "Start": "2026-11-01", "End": "2027-01-01" })
    );
    Ok(())
}

/// A month whose services don't fit one page continues on the next.
#[tokio::test]
async fn joins_pages() -> Result<()> {
    let first = ANSWER.replacen('{', r#"{ "NextPageToken": "more","#, 1);
    let (outcome, requests) = fetch_with(&[(200, &first), (200, ANSWER)]).await?;
    let [Fact::Bill(bill)] = &outcome.expect("both answers are understood")[..] else {
        panic!("expected one bill");
    };

    assert_eq!(bill.months.len(), 2);
    assert_eq!(amount_of(bill, 0), "25.27");
    assert!(!requests[0].contains("NextPageToken"));
    assert!(requests[1].contains(r#""NextPageToken":"more""#));
    Ok(())
}

fn amount_of(bill: &Bill, month: usize) -> String {
    format!("{:.2}", bill.months[month].total())
}

/// An account that used nothing has a bill too.
#[test]
fn a_bill_can_be_empty() {
    let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    let results = vec![ResultByTime {
        time_period: TimePeriod { start: today },
        groups: vec![],
    }];
    let bill = bill(results, today).expect("nothing is wrong with it");
    assert_eq!(bill.to_string(), "December 2026 so far: 0.00 USD");
}

/// Anything that isn't understood is reported as such, and not as a bill of
/// nothing.
#[tokio::test]
async fn a_changed_answer_is_drift() -> Result<()> {
    for changed in [
        ANSWER.replace("ResultsByTime", "Results"),
        ANSWER.replace("\"Groups\"", "\"Items\""),
        ANSWER.replace("UnblendedCost", "NetCost"),
        ANSWER.replace("\"12.5\"", "\"12,5\""),
        ANSWER.replacen("USD", "EUR", 1),
        r#"{"ResultsByTime":[]}"#.to_string(),
        "<html>".to_string(),
    ] {
        let (outcome, _) = fetch_with(&[(200, &changed)]).await?;
        assert!(
            matches!(outcome, Err(Failure::Drifted(_))),
            "{outcome:?} for {changed}"
        );
    }
    Ok(())
}

#[test]
fn errors_say_whose_problem_it_is() {
    let of =
        |status: u16, body: &str| failure(StatusCode::from_u16(status).unwrap(), body.as_bytes());

    assert_eq!(
        of(
            400,
            r#"{"__type":"com.amazon.coral.service#AccessDeniedException",
                "Message":"User is not authorized"}"#
        ),
        Failure::Rejected("User is not authorized (AccessDeniedException)".into())
    );
    assert_eq!(
        of(400, r#"{"__type":"UnrecognizedClientException"}"#),
        Failure::Rejected("UnrecognizedClientException".into())
    );
    assert_eq!(
        of(
            400,
            r#"{"__type":"LimitExceededException","message":"Slow down"}"#
        ),
        Failure::Unavailable("Slow down (LimitExceededException)".into())
    );
    assert!(matches!(of(503, "<html>"), Failure::Unavailable(_)));
    assert!(matches!(
        of(
            400,
            r#"{"__type":"ValidationException","message":"Unknown metric"}"#
        ),
        Failure::Drifted(_)
    ));
    assert!(matches!(of(301, ""), Failure::Drifted(_)));
}
