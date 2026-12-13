use crate::cli::list_query;
use crate::cli::problem_json::http_error_list;
use crate::cli::style;
use crate::config::auth::load_auth_config;
use crate::config::config::Config;
use crate::exit_code;
use clap::ArgMatches;
use clap::Command;
use clap::{Arg, ArgAction};
use cli_table::{Table, WithTitle};
use serde::Deserialize;

pub(crate) fn command_config() -> Command {
    Command::new("list").about("List secrets").arg(
        Arg::new("namespace")
            .short('n')
            .long("namespace")
            .action(ArgAction::Append)
            .help("Only this namespace (repeatable; any of them)"),
    )
}

#[derive(Deserialize)]
struct SecretOutput {
    id: String,
    name: String,
    namespace: String,
    created_at: String,
    updated_at: Option<String>,
}

#[derive(Table)]
struct SecretTableItem {
    #[table(title = "Id")]
    id: String,
    #[table(title = "Name")]
    name: String,
    #[table(title = "Namespace")]
    namespace: String,
    #[table(title = "Created at (UTC)")]
    created_at: String,
    #[table(title = "Updated at (UTC)")]
    updated_at: String,
}

/// The query parameter each argument fills.
const QUERY: &[(&str, &str)] = &[("namespace", "namespace")];

/// `GET /secrets` with the query of `args`, and the namespaces it asks for.
fn list_request(
    client: &reqwest::Client,
    api_url: &str,
    args: &ArgMatches,
) -> (reqwest::RequestBuilder, String) {
    list_query::request(client, &format!("{api_url}/secrets"), args, QUERY)
}

pub(crate) async fn execute(
    args: &ArgMatches,
    mut configuration: Config,
    client: &reqwest::Client,
) {
    let api_url = configuration.get_api_url();
    let auth_config = load_auth_config(configuration.name.clone());
    let (request, ns_label) = list_request(client, &api_url, args);
    let request = request
        .header("Authorization", format!("Bearer {}", auth_config.token))
        .send()
        .await;

    match request {
        Ok(response) => {
            let status = response.status();
            if status != 200 {
                style::print_error(&http_error_list(status.as_u16(), "secrets", &ns_label));
                exit_code::from_http_status(status.as_u16()).exit();
            }

            let secret_list: Vec<SecretOutput> = match response.json().await {
                Ok(list) => list,
                Err(e) => {
                    eprintln!("Failed to parse secret list: {}", e);
                    exit_code::ExitCode::General.exit();
                }
            };

            let secrets: Vec<SecretTableItem> = secret_list
                .into_iter()
                .map(|s| SecretTableItem {
                    id: s.id,
                    name: s.name,
                    namespace: s.namespace,
                    created_at: style::format_date(&s.created_at),
                    updated_at: style::format_date(&s.updated_at.unwrap_or_default()),
                })
                .collect();

            style::print_table(secrets.with_title());
        }
        Err(error) => {
            eprintln!("Failed to fetch secrets: {}", error);
            exit_code::from_reqwest_error(&error).exit();
        }
    }
}

#[cfg(test)]
mod query_tests {
    use super::{command_config, list_request};

    fn requested_url(argv: &[&str]) -> String {
        let args = command_config()
            .try_get_matches_from(std::iter::once("list").chain(argv.iter().copied()))
            .expect("valid arguments");
        list_request(&reqwest::Client::new(), "http://ring.test", &args)
            .0
            .build()
            .expect("a request")
            .url()
            .to_string()
    }

    #[test]
    fn several_namespaces_are_all_sent() {
        assert_eq!(
            requested_url(&["-n", "prod", "--namespace", "staging"]),
            "http://ring.test/secrets?namespace=prod&namespace=staging"
        );
    }

    #[test]
    fn a_namespace_is_encoded() {
        assert_eq!(
            requested_url(&["-n", "a#b&c"]),
            "http://ring.test/secrets?namespace=a%23b%26c"
        );
    }
}
