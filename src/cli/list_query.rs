//! The query of a list request, as pairs the request builder encodes.
//!
//! Gluing `key=value` by hand lets a value cut the query short (`#`), add a
//! parameter (`&`) or change (`+` reads as a space). Pairs passed to
//! `reqwest::RequestBuilder::query` reach the server as given.

use clap::ArgMatches;

/// One `(parameter, value)` pair per value of each argument in `mapping`,
/// given as `(argument id, query parameter)`, in that order.
pub(crate) fn params(
    args: &ArgMatches,
    mapping: &[(&str, &'static str)],
) -> Vec<(&'static str, String)> {
    let mut params = Vec::new();
    for (arg, key) in mapping {
        if let Some(values) = args.get_many::<String>(arg) {
            params.extend(values.map(|value| (*key, value.clone())));
        }
    }
    params
}

/// A GET of `url` carrying the query of `args` under `mapping`, and the
/// namespaces it asks for, for its error messages.
pub(crate) fn request(
    client: &reqwest::Client,
    url: &str,
    args: &ArgMatches,
    mapping: &[(&str, &'static str)],
) -> (reqwest::RequestBuilder, String) {
    let params = params(args, mapping);
    let label = namespace_label(&params);
    (client.get(url).query(&params), label)
}

/// The namespaces a list asked for, for its error messages: `all` when none.
pub(crate) fn namespace_label(params: &[(&str, String)]) -> String {
    let namespaces: Vec<&str> = params
        .iter()
        .filter(|(key, _)| *key == "namespace")
        .map(|(_, value)| value.as_str())
        .collect();
    if namespaces.is_empty() {
        "all".to_string()
    } else {
        namespaces.join(",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_namespace_label_lists_what_was_asked() {
        assert_eq!(namespace_label(&[]), "all");
        let params = [
            ("namespace", "a".to_string()),
            ("status", "running".to_string()),
            ("namespace", "b".to_string()),
        ];
        assert_eq!(namespace_label(&params), "a,b");
    }
}
