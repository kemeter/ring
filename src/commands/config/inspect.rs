use crate::api::dto::config::ConfigOutput;
use crate::cli::problem_json::http_error;
use crate::cli::style;
use crate::config::auth::load_auth_config;
use crate::config::config::Config;
use crate::exit_code::{self, ExitCode};
use clap::Arg;
use clap::ArgMatches;
use clap::Command;
use serde_json::Value;
use std::collections::HashMap;

pub(crate) fn command_config() -> Command {
    Command::new("inspect")
        .about("Inspect a config map")
        .arg(
            Arg::new("config")
                .help("Config id, or its name with --namespace")
                .required(true),
        )
        .arg(
            Arg::new("namespace")
                .short('n')
                .long("namespace")
                .help("Namespace of the config: looks it up by name, or checks the id is in it"),
        )
}

/// Why a config could not be shown: the message to print and the exit code.
type Failure = (String, ExitCode);

/// The config `target` names. Without a namespace, `target` is an id. With
/// one, it is first taken as a name in that namespace, then as an id, which
/// must then be in that namespace: an id from another namespace is reported
/// as not found there rather than shown.
async fn resolve(
    client: &reqwest::Client,
    api_url: &str,
    token: &str,
    target: &str,
    namespace: Option<&str>,
) -> Result<ConfigOutput, Failure> {
    let Some(namespace) = namespace else {
        return get_by_id(client, api_url, token, target).await;
    };

    let response = client
        .get(format!("{api_url}/configs"))
        .query(&[("namespace", namespace), ("name", target)])
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(transport)?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err((
            http_error(status, "config", &format!("{namespace}/{target}")),
            exit_code::from_http_status(status),
        ));
    }
    let by_name: Vec<ConfigOutput> = response.json().await.map_err(unreadable)?;
    if let Some(config) = by_name.into_iter().next() {
        return Ok(config);
    }

    let not_found = || {
        (
            format!("error: config '{target}' not found in namespace '{namespace}'"),
            ExitCode::NotFound,
        )
    };
    // The list above already passed the token's scope, so a 403 here means
    // the id belongs to a namespace the token cannot see: not in this one.
    match get_by_id(client, api_url, token, target).await {
        Ok(config) if config.namespace == namespace => Ok(config),
        Ok(_) => Err(not_found()),
        Err((_, ExitCode::NotFound | ExitCode::Auth)) => Err(not_found()),
        Err(failure) => Err(failure),
    }
}

async fn get_by_id(
    client: &reqwest::Client,
    api_url: &str,
    token: &str,
    id: &str,
) -> Result<ConfigOutput, Failure> {
    // The id is one path segment, encoded: `abc#x` must not ask for `abc`.
    let mut url = reqwest::Url::parse(api_url).map_err(|e| {
        (
            format!("error: invalid API URL '{api_url}': {e}"),
            ExitCode::General,
        )
    })?;
    url.path_segments_mut()
        .map_err(|_| {
            (
                format!("error: invalid API URL '{api_url}'"),
                ExitCode::General,
            )
        })?
        .pop_if_empty()
        .extend(["configs", id]);
    let response = client
        .get(url)
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(transport)?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err((
            http_error(status, "config", id),
            exit_code::from_http_status(status),
        ));
    }
    response.json().await.map_err(unreadable)
}

fn transport(err: reqwest::Error) -> Failure {
    (
        format!("Error: Failed to retrieve configuration details: {err}"),
        exit_code::from_reqwest_error(&err),
    )
}

fn unreadable(err: reqwest::Error) -> Failure {
    (format!("Failed to parse config: {err}"), ExitCode::General)
}

pub(crate) async fn execute(
    args: &ArgMatches,
    mut configuration: Config,
    client: &reqwest::Client,
) {
    let target = args.get_one::<String>("config").unwrap();
    let namespace = args.get_one::<String>("namespace").map(String::as_str);
    let api_url = configuration.get_api_url();
    let auth_config = load_auth_config(configuration.name.clone());

    let config = match resolve(client, &api_url, &auth_config.token, target, namespace).await {
        Ok(config) => config,
        Err((message, code)) => {
            style::print_error(&message);
            code.exit();
        }
    };

    let data: Value = match serde_json::from_str(&config.data) {
        Ok(data) => data,
        Err(e) => {
            eprintln!("Failed to parse config data as JSON: {e}");
            ExitCode::General.exit();
        }
    };

    let data_config: HashMap<String, String> = data
        .as_object()
        .unwrap_or(&serde_json::Map::new())
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect();

    println!("-------");
    println!();
    println!("Name:         {}", config.name);
    println!("Namespace:    {}", config.namespace);
    println!("Labels:       {}", config.labels);
    println!();
    println!("Data");
    println!("====");

    for (key, value) in data_config {
        println!("{}:", key);
        println!("----");
        println!("{}", value);
        println!();
    }
}

#[cfg(test)]
mod tests {
    use super::resolve;
    use crate::api::testing::{ADMIN_ID, TestApp};
    use crate::exit_code::ExitCode;
    use crate::models::users::Role;

    /// The API served on a local port, and an admin token for it. The shared
    /// fixtures hold `production/app.properties`, `production/redis.conf`,
    /// `staging/app.properties` and `kemeter/nginx.conf`.
    async fn served() -> (String, String) {
        let app = TestApp::anonymous().await;
        let token = app.session(ADMIN_ID, Role::Admin).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = app.router();
        tokio::spawn(async move { axum::serve(listener, router).await });
        (url, token)
    }

    async fn inspect(target: &str, namespace: Option<&str>) -> Result<(String, String), ExitCode> {
        let (url, token) = served().await;
        resolve(&reqwest::Client::new(), &url, &token, target, namespace)
            .await
            .map(|config| (config.namespace, config.name))
            .map_err(|(_, code)| code)
    }

    async fn id_of(namespace: &str, name: &str) -> String {
        let (url, token) = served().await;
        resolve(&reqwest::Client::new(), &url, &token, name, Some(namespace))
            .await
            .expect("the fixture config")
            .id
    }

    #[tokio::test]
    async fn a_name_is_looked_up_in_its_namespace() {
        // `app.properties` exists in two namespaces: the one asked for wins.
        assert_eq!(
            inspect("app.properties", Some("staging")).await,
            Ok(("staging".to_string(), "app.properties".to_string()))
        );
        assert_eq!(
            inspect("app.properties", Some("production")).await,
            Ok(("production".to_string(), "app.properties".to_string()))
        );
    }

    #[tokio::test]
    async fn an_id_is_shown_without_a_namespace() {
        let id = id_of("kemeter", "nginx.conf").await;
        assert_eq!(
            inspect(&id, None).await,
            Ok(("kemeter".to_string(), "nginx.conf".to_string()))
        );
    }

    #[tokio::test]
    async fn an_id_with_its_own_namespace_is_shown() {
        let id = id_of("kemeter", "nginx.conf").await;
        assert_eq!(
            inspect(&id, Some("kemeter")).await,
            Ok(("kemeter".to_string(), "nginx.conf".to_string()))
        );
    }

    #[tokio::test]
    async fn an_id_from_another_namespace_is_not_found_there() {
        let id = id_of("kemeter", "nginx.conf").await;
        assert_eq!(
            inspect(&id, Some("production")).await,
            Err(ExitCode::NotFound)
        );
    }

    #[tokio::test]
    async fn an_id_is_one_path_segment() {
        let id = id_of("kemeter", "nginx.conf").await;
        // Unencoded, `#old` would be dropped and the config shown.
        assert_eq!(
            inspect(&format!("{id}#old"), Some("kemeter")).await,
            Err(ExitCode::NotFound)
        );
        assert_eq!(
            inspect(&format!("{id}#old"), None).await,
            Err(ExitCode::NotFound)
        );
    }

    #[tokio::test]
    async fn a_restricted_token_gets_not_found_for_an_id_outside_the_namespace() {
        let staging_id = id_of("staging", "app.properties").await;
        let app = TestApp::anonymous().await;
        let token = app.pat(&["configs:read"], &["production"]).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = app.router();
        tokio::spawn(async move { axum::serve(listener, router).await });

        let found = resolve(
            &reqwest::Client::new(),
            &url,
            &token,
            &staging_id,
            Some("production"),
        )
        .await
        .map_err(|(_, code)| code);
        assert_eq!(found.map(|c| c.name), Err(ExitCode::NotFound));
    }

    #[tokio::test]
    async fn an_unknown_name_or_id_is_not_found() {
        assert_eq!(
            inspect("missing.conf", Some("production")).await,
            Err(ExitCode::NotFound)
        );
        assert_eq!(inspect("no-such-id", None).await, Err(ExitCode::NotFound));
    }

    #[test]
    fn the_namespace_is_optional_and_the_config_required() {
        let parse = |argv: &[&str]| super::command_config().try_get_matches_from(argv);
        assert!(parse(&["inspect"]).is_err());
        assert!(parse(&["inspect", "id"]).is_ok());
        assert!(parse(&["inspect", "app.properties", "-n", "production"]).is_ok());
    }
}
