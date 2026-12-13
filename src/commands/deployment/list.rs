use crate::api::dto::deployment::DeploymentOutput;
use crate::cli::list_query;
use crate::cli::output::{output_arg, output_format};
use crate::cli::problem_json::http_error_list;
use crate::cli::style;
use crate::config::auth::load_auth_config;
use crate::config::config::Config;
use crate::exit_code;
use clap::Arg;
use clap::ArgMatches;
use clap::{ArgAction, Command};
use cli_table::{Table, WithTitle, format::Justify};

pub(crate) fn command_config() -> Command {
    Command::new("list")
        .about("List deployments")
        .arg(
            Arg::new("namespace")
                .action(ArgAction::Append)
                .short('n')
                .long("namespace")
                .help("Only this namespace (repeatable; any of them)"),
        )
        .arg(
            Arg::new("status")
                .action(ArgAction::Append)
                .short('s')
                .long("status")
                .help("Filter by status (pending, progressing, running, backing_off, completed, failed, deleted); deleted deployments are hidden unless asked for"),
        )
        .arg(
            Arg::new("reason")
                .action(ArgAction::Append)
                .long("reason")
                .help("Filter by reason, e.g. crash_loop or image_pull"),
        )
        .arg(
            Arg::new("type")
                .long("type")
                .help("Filter by type (worker or job)")
                .value_parser(["worker", "job"]),
        )
        .arg(
            Arg::new("label")
                .action(ArgAction::Append)
                .short('l')
                .long("label")
                .help("Filter by label, e.g. -l env=prod (repeatable; all must match)"),
        )
        .arg(output_arg())
}

#[derive(Table)]
struct DeploymentTableItem {
    #[table(title = "ID", justify = "Justify::Right")]
    id: String,
    #[table(title = "Created at (UTC)")]
    created_at: String,
    #[table(title = "Updated at (UTC)")]
    updated_at: String,
    #[table(title = "Namespace")]
    namespace: String,
    #[table(title = "Name")]
    name: String,
    #[table(title = "Image")]
    image: String,
    #[table(title = "Runtime")]
    runtime: String,
    #[table(title = "Kind")]
    kind: String,
    #[table(title = "Replicas")]
    replicas: String,
    #[table(title = "Status")]
    status: String,
    #[table(title = "Reason")]
    reason: String,
}

/// The query parameter each argument fills.
const QUERY: &[(&str, &str)] = &[
    ("namespace", "namespace"),
    ("status", "status"),
    ("reason", "reason"),
    ("type", "kind"),
    ("label", "label"),
];

/// `GET /deployments` with the query of `args`, and the namespaces it asks for.
fn list_request(
    client: &reqwest::Client,
    api_url: &str,
    args: &ArgMatches,
) -> (reqwest::RequestBuilder, String) {
    list_query::request(client, &format!("{api_url}/deployments"), args, QUERY)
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
                style::print_error(&http_error_list(status.as_u16(), "deployments", &ns_label));
                exit_code::from_http_status(status.as_u16()).exit();
            }

            let body = match response.text().await {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("Failed to read deployment list response: {}", e);
                    exit_code::ExitCode::General.exit();
                }
            };

            let body = match args.get_many::<String>("reason") {
                Some(reasons) => {
                    let reasons: Vec<&str> = reasons.map(String::as_str).collect();
                    match keep_reasons(&body, &reasons) {
                        Ok(kept) => kept,
                        Err(e) => {
                            eprintln!("Failed to parse deployment list: {}", e);
                            exit_code::ExitCode::General.exit();
                        }
                    }
                }
                None => body,
            };

            if output_format(args).is_json() {
                println!("{}", body);
                return;
            }

            let deployments_list: Vec<DeploymentOutput> = match serde_json::from_str(&body) {
                Ok(list) => list,
                Err(e) => {
                    eprintln!("Failed to parse deployment list: {}", e);
                    exit_code::ExitCode::General.exit();
                }
            };

            let mut deployments = vec![];
            for deployment in deployments_list {
                let reason = reason_cell(&deployment);
                deployments.push(DeploymentTableItem {
                    id: deployment.id,
                    created_at: style::format_date(&deployment.created_at),
                    updated_at: style::format_date(&deployment.updated_at),
                    namespace: deployment.namespace,
                    name: deployment.name,
                    image: deployment.image,
                    runtime: deployment.runtime,
                    kind: deployment.kind,
                    // running/target, where target follows the autoscaler when
                    // the deployment opted in. Showing the declared `replicas`
                    // there would read as "2/2 instances" on a deployment Ring
                    // has scaled to 8.
                    reason,
                    replicas: {
                        let target = match (&deployment.autoscale, deployment.desired_replicas) {
                            (Some(_), Some(desired)) => desired,
                            _ => deployment.replicas,
                        };
                        let marker = if deployment.autoscale.is_some() {
                            "*"
                        } else {
                            ""
                        };
                        format!("{}/{}{}", deployment.instances.len(), target, marker)
                    },
                    status: style::status(&deployment.status),
                })
            }

            style::print_table(deployments.with_title());
        }
        Err(error) => {
            eprintln!("Error fetching deployments: {}", error);
            exit_code::from_reqwest_error(&error).exit();
        }
    }
}

/// The Reason column: why it is backing off or failed, or else why some of its
/// instances are not running while others serve (`2 waiting: insufficient_resources`).
fn reason_cell(deployment: &DeploymentOutput) -> String {
    if let Some(failure) = &deployment.failure {
        return failure.reason.clone();
    }
    let Some(waiting) = &deployment.waiting else {
        return String::new();
    };
    let target = match (&deployment.autoscale, deployment.desired_replicas) {
        (Some(_), Some(desired)) => desired,
        _ => deployment.replicas,
    } as usize;
    match target.saturating_sub(deployment.instances.len()) {
        0 => String::new(),
        missing => format!("{missing} waiting: {}", waiting.reason),
    }
}

/// Keep the deployments failing for one of `reasons`. The server filters on
/// this too, but one older than the filter ignores it and answers with every
/// deployment.
fn keep_reasons(body: &str, reasons: &[&str]) -> serde_json::Result<String> {
    let mut deployments: Vec<serde_json::Value> = serde_json::from_str(body)?;
    deployments.retain(|deployment| {
        deployment["failure"]["reason"]
            .as_str()
            .is_some_and(|reason| reasons.contains(&reason))
    });
    serde_json::to_string(&deployments)
}

#[cfg(test)]
mod tests {
    use super::{command_config, keep_reasons, list_request, reason_cell};
    use crate::api::dto::deployment::DeploymentOutput;

    fn output(json: serde_json::Value) -> DeploymentOutput {
        let mut base = serde_json::json!({
            "id": "d1", "created_at": "", "updated_at": "", "status": "running",
            "restart_count": 0, "name": "web", "runtime": "docker", "kind": "worker",
            "namespace": "default", "image": "nginx", "command": [], "config": null,
            "replicas": 3, "labels": {}, "environment": {}, "volumes": [],
            "health_checks": [], "ports": [], "instances": [{"id": "a"}]
        });
        for (k, v) in json.as_object().unwrap() {
            base[k] = v.clone();
        }
        serde_json::from_value(base).expect("a DeploymentOutput")
    }

    #[test]
    fn reason_cell_counts_the_instances_waiting() {
        let d = output(serde_json::json!({
            "waiting": {"reason": "insufficient_resources", "message": "needs 300 MiB"}
        }));
        assert_eq!(reason_cell(&d), "2 waiting: insufficient_resources");
    }

    #[test]
    fn reason_cell_prefers_the_failure() {
        let d = output(serde_json::json!({
            "status": "backing_off",
            "failure": {"reason": "crash_loop", "message": ""}
        }));
        assert_eq!(reason_cell(&d), "crash_loop");
    }

    #[test]
    fn reason_cell_is_empty_when_nothing_is_missing() {
        let d = output(serde_json::json!({
            "replicas": 1,
            "waiting": {"reason": "insufficient_resources", "message": ""}
        }));
        assert_eq!(reason_cell(&d), "");
        assert_eq!(reason_cell(&output(serde_json::json!({}))), "");
    }

    #[test]
    fn keep_reasons_keeps_only_the_matching_failures() {
        let body = r#"[
            {"name": "a", "failure": {"reason": "crash_loop", "message": ""}},
            {"name": "b", "failure": {"reason": "image_pull", "message": ""}},
            {"name": "c", "failure": null}
        ]"#;

        let kept: serde_json::Value =
            serde_json::from_str(&keep_reasons(body, &["crash_loop"]).unwrap()).unwrap();

        assert_eq!(kept.as_array().unwrap().len(), 1);
        assert_eq!(kept[0]["name"], "a");
    }

    #[test]
    fn keep_reasons_matches_nothing_on_a_server_without_failures() {
        let body = include_str!("../../fixtures/deployments_v0_12_0.json");

        assert_eq!(keep_reasons(body, &["crash_loop"]).unwrap(), "[]");
    }

    /// The URL `ring deployment list` requests for `argv`.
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
    fn no_filter_requests_no_query() {
        assert_eq!(requested_url(&[]), "http://ring.test/deployments");
    }

    #[test]
    fn several_namespaces_are_all_sent() {
        assert_eq!(
            requested_url(&["-n", "prod", "--namespace", "staging"]),
            "http://ring.test/deployments?namespace=prod&namespace=staging"
        );
    }

    #[test]
    fn values_are_encoded_so_they_cannot_cut_or_add_a_parameter() {
        let url = requested_url(&["-n", "prod#old", "-s", "failed", "-l", "a&b=c+d"]);
        assert_eq!(
            url,
            "http://ring.test/deployments?namespace=prod%23old&status=failed&label=a%26b%3Dc%2Bd"
        );
        let parsed = url::Url::parse(&url).unwrap();
        let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            pairs,
            [
                ("namespace".to_string(), "prod#old".to_string()),
                ("status".to_string(), "failed".to_string()),
                ("label".to_string(), "a&b=c+d".to_string()),
            ]
        );
    }

    #[test]
    fn every_filter_maps_onto_its_parameter() {
        assert_eq!(
            requested_url(&[
                "-s",
                "running",
                "-s",
                "failed",
                "--reason",
                "crash_loop",
                "--type",
                "job",
                "-l",
                "env=prod",
                "-l",
                "tier",
            ]),
            "http://ring.test/deployments?status=running&status=failed&reason=crash_loop&kind=job&label=env%3Dprod&label=tier"
        );
    }
}
