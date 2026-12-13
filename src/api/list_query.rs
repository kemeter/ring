//! The query string of a list endpoint, read strictly.
//!
//! A list filter that cannot be honoured must not answer as if it had been:
//! an ignored key widens the result (a typo in `?namespaces=` lists every
//! namespace) and an empty or unreadable value narrows it to nothing. Both
//! read as a valid answer, so both are refused with a 400 instead.
//!
//! Each key may be given bare or with a `[]` suffix (`namespace=a` and
//! `namespace[]=a` are the same filter), and repeated to give several values.

use std::collections::HashMap;

use axum::response::{IntoResponse, Response};
use http::StatusCode;

use crate::api::validation::problem_response;

/// The values given for each accepted key, in the order they came.
#[derive(Debug, Default)]
pub(crate) struct ListQuery {
    values: HashMap<&'static str, Vec<String>>,
}

impl ListQuery {
    /// Read `query`, accepting only the keys in `accepted`. Refuses an unknown
    /// key, an empty value, and a key or value that is not UTF-8 once decoded.
    pub(crate) fn parse(
        query: Option<&str>,
        accepted: &[&'static str],
    ) -> Result<Self, QueryError> {
        let mut values: HashMap<&'static str, Vec<String>> = HashMap::new();

        for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
            let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));

            let key = decode(raw_key).ok_or_else(|| {
                bad_request("a query parameter name is not valid UTF-8".to_string())
            })?;
            let bare = key.strip_suffix("[]").unwrap_or(&key);
            let Some(&known) = accepted.iter().find(|k| **k == bare) else {
                return Err(bad_request(format!(
                    "unknown query parameter `{bare}`; accepted: {}",
                    accepted.join(", ")
                )));
            };

            let value = decode(raw_value).ok_or_else(|| {
                bad_request(format!("query parameter `{known}` is not valid UTF-8"))
            })?;
            if value.is_empty() {
                return Err(bad_request(format!(
                    "query parameter `{known}` cannot be empty"
                )));
            }

            values.entry(known).or_default().push(value);
        }

        Ok(Self { values })
    }

    /// Every value given for `key`; empty when it was not given.
    pub(crate) fn all(&mut self, key: &str) -> Vec<String> {
        self.values.remove(key).unwrap_or_default()
    }

    /// Every value given for `key`, each read by `parse`. The first value
    /// `parse` refuses is answered with a 400 naming it.
    pub(crate) fn all_parsed<T>(
        &mut self,
        key: &str,
        parse: impl Fn(&str) -> Option<T>,
    ) -> Result<Vec<T>, QueryError> {
        self.all(key)
            .into_iter()
            .map(|value| {
                parse(&value).ok_or_else(|| {
                    bad_request(format!(
                        "invalid value `{value}` for query parameter `{key}`"
                    ))
                })
            })
            .collect()
    }

    /// The boolean `key`: `true` or `false`, given at most once.
    pub(crate) fn flag(&mut self, key: &str) -> Result<bool, QueryError> {
        let values = self.all(key);
        match values.as_slice() {
            [] => Ok(false),
            [one] if one == "true" => Ok(true),
            [one] if one == "false" => Ok(false),
            [one] => Err(bad_request(format!(
                "invalid value `{one}` for query parameter `{key}`; expected `true` or `false`"
            ))),
            _ => Err(bad_request(format!(
                "query parameter `{key}` is given more than once"
            ))),
        }
    }
}

/// A query string a list endpoint refuses, answered as a 400 problem whose
/// detail names the parameter or value at fault.
#[derive(Debug)]
pub(crate) struct QueryError(pub(crate) String);

impl IntoResponse for QueryError {
    fn into_response(self) -> Response {
        problem_response(StatusCode::BAD_REQUEST, "Bad Request", self.0)
    }
}

fn bad_request(detail: String) -> QueryError {
    QueryError(detail)
}

/// Decode one `application/x-www-form-urlencoded` component: `+` is a space
/// and `%XX` a byte. A `%` not followed by two hex digits is kept as is, as
/// browsers and `form_urlencoded` do. `None` when the bytes are not UTF-8.
fn decode(component: &str) -> Option<String> {
    let bytes = component.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => match (
                bytes.get(i + 1).and_then(|b| (*b as char).to_digit(16)),
                bytes.get(i + 2).and_then(|b| (*b as char).to_digit(16)),
            ) {
                (Some(high), Some(low)) => {
                    out.push((high * 16 + low) as u8);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: &[&str] = &["namespace", "status", "instances"];

    fn parse(query: &str) -> Result<ListQuery, StatusCode> {
        ListQuery::parse(Some(query), KEYS).map_err(|e| e.into_response().status())
    }

    #[test]
    fn bare_and_bracketed_keys_collect_together_in_order() {
        let mut q = parse("namespace=a&namespace[]=b&namespace=c").unwrap();
        assert_eq!(q.all("namespace"), ["a", "b", "c"]);
    }

    #[test]
    fn values_are_form_decoded() {
        let mut q = parse("namespace=env%3Dprod&status=a+b&instances=100%").unwrap();
        assert_eq!(q.all("namespace"), ["env=prod"]);
        assert_eq!(q.all("status"), ["a b"]);
        assert_eq!(q.all("instances"), ["100%"]);
    }

    #[test]
    fn an_encoded_bracket_suffix_is_the_same_key() {
        let mut q = parse("namespace%5B%5D=a").unwrap();
        assert_eq!(q.all("namespace"), ["a"]);
    }

    #[test]
    fn no_query_is_no_filter() {
        let mut q = ListQuery::parse(None, KEYS).unwrap();
        assert!(q.all("namespace").is_empty());
        let mut q = parse("&&").unwrap();
        assert!(q.all("namespace").is_empty());
    }

    #[test]
    fn refuses_unknown_empty_and_non_utf8() {
        for query in [
            "namespaces=a",
            "namespace=",
            "namespace",
            "namespace=%FF",
            "%FF=a",
        ] {
            assert_eq!(
                parse(query).unwrap_err(),
                StatusCode::BAD_REQUEST,
                "{query}"
            );
        }
    }

    #[test]
    fn flag_is_strict() {
        assert!(parse("instances=true").unwrap().flag("instances").unwrap());
        assert!(!parse("instances=false").unwrap().flag("instances").unwrap());
        assert!(!parse("").unwrap().flag("instances").unwrap());
        for query in [
            "instances=1",
            "instances=TRUE",
            "instances=true&instances=true",
        ] {
            let status = parse(query)
                .unwrap()
                .flag("instances")
                .unwrap_err()
                .into_response()
                .status();
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        }
    }

    #[test]
    fn all_parsed_names_the_refused_value() {
        let mut q = parse("status=ok&status=nope").unwrap();
        let err = q
            .all_parsed("status", |v| (v == "ok").then_some(()))
            .unwrap_err();
        assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
    }
}
