---
name: account-integration
description: Add an account integration (reading a bill or other data about an account from an online service like AWS or GitHub) to sandpolis-account, or check the existing ones against their services' current APIs and repair what drifted. Use when asked to support, integrate, maintain or fix a service under sandpolis-account/src/integration.
---

# Account integrations

An integration reads data about an account from the API of the service it's on.
The server runs it, and clients show the result on the account's node. Read
`sandpolis-account/src/integration/mod.rs` first, then `aws/` as the example to
follow.

There are two jobs. Told to support a service, do **Add**. Told to maintain the
integrations, or that one is failing, do **Maintain**.

## Rules for both

- **Work from the service's own documentation**, fetched now. What you remember
  of an API is out of date. Where the service publishes a machine-readable
  description (an OpenAPI document, an SDK's service model), prefer it to prose,
  and search the changelog for deprecations.
- **Never guess at an answer.** Declare only the fields you need, and declare
  them as required, so that a missing one fails to parse and becomes
  `Failure::Drifted`. No `#[serde(default)]`, no `unwrap_or_default()`. An
  `Option` is only for what the documentation says may be absent.
- **Requests read.** An integration never changes anything in the account, and
  the credential it asks for is the least that works. Say which permission that
  is on the config type.
- **Credentials stay in the realm config.** They're `roniker::Secret`s, and
  never go into a fact, a log line or an error message.
- **No SDKs.** One or two requests through `HttpFetcher::call` don't need one.
- **Say what you couldn't check.** Without an account on the service, the
  request was never really made: write that in the PR.

## Add

1. Find out, and keep the links:
   - which endpoint has the data, and which version of the API it's in
   - how to authenticate, and the narrowest permission that does
   - what a request costs, the rate limit, and how often the data changes
   - how it paginates, and what its errors look like
   If the data is only on a website, or takes a partner agreement, stop and
   report that instead.
2. Pick the `Fact` for it. A fact is a kind of data, not a service: a second
   service with a bill reports a `Bill`. If none fits, add a variant **at the
   end** of `Fact` with its `Display` and `summary`, described in terms another
   service could fill in too. Never change the fields of an existing one: rows
   already stored would no longer decode.
3. Add a variant to `IntegrationConfig` in `sandpolis-account/src/config.rs`,
   with a struct of its own in the same file. Each secret needs
   `#[serde(serialize_with = "sandpolis_instance::realm::config::serialize_secret")]`,
   or writing the config back destroys it.
4. Write `sandpolis-account/src/integration/<service>/mod.rs`:
   - Module docs: what is read, and a link to each page you worked from. The
     next maintenance starts from these.
   - `INFO`, with today's date in `verified`, and a `refresh_after` that suits
     the price and how often the data changes.
   - `fetch`, as a wrapper around a function that takes the endpoint, so that
     tests can point it at `testing::serve`.
   - A limit on the number of pages.
   - Every error the documentation lists, sorted by who can do something about
     it: the user (`Rejected`), nobody (`Unavailable`), or us (`Drifted`, which
     is also where unknown ones go). `Unavailable` is retried every hour, so an
     error that lasts and costs money isn't one.
5. Add the module to `integration/mod.rs`, and its arms to the two `match`es in
   `integration/service.rs`.
6. Test against a fixture: the documentation's sample answer, or a real one with
   every name, number and id replaced. Cover the request that is sent, the facts
   that come out, pagination, each class of error, and that an answer with a
   needed field renamed is `Drifted`. Test signing against the service's
   published vectors, if it has any.

## Maintain

Take the integrations one at a time, or only the one you were told about:

1. Fetch every page its module docs link to, and look through the service's
   changelog from `INFO.verified` to today.
2. Compare them with the code: the endpoint and version, authentication, each
   request parameter, each field that is parsed, pagination, the list of errors,
   the price and the rate limit.
3. If a user reported a failure, the message after "integration needs an update"
   says which field or error code it was. Start there.
4. Fix what changed. Change the fixture first, to what the service answers now,
   and watch the test fail before changing the code. Fix links that moved.
5. If something is deprecated but still works, move off it now and give the
   shutdown date in the PR.
6. Set `verified` to today on every integration you changed. When nothing
   changed anywhere, report what you compared, and don't open a PR for the date
   alone.

If a service dropped the data altogether, don't replace it with something
similar. Report it, and let the user decide whether the integration goes.

## Check

```sh
cargo test -p sandpolis-account --lib --features server
cargo test -p sandpolis --lib --features server,agent,client config
```

The second one covers reading and writing the config, and that the realm config
LSP knows the new types.
