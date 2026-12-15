use bollard::Docker;
use bollard::models::ContainerSummaryStateEnum;
use bollard::query_parameters::ListContainersOptionsBuilder;

fn build_list_options(_status: &str) -> bollard::query_parameters::ListContainersOptions {
    // Always list every container (`all = true`) and filter by state
    // client-side (see `matches_status`). We deliberately do NOT push a
    // server-side `status` filter: Podman's Docker-compatible API rejects
    // `restarting` (it has no such state) and fails the whole request, which
    // `list_*` then swallows into an empty Vec — making the scheduler believe a
    // deployment has 0 live instances and spawn one new container every tick,
    // unbounded. Listing all and filtering in-process behaves identically on
    // Docker and Podman.
    //
    // `all` MUST be unconditional: with `all = false` Docker returns running
    // containers only, so a `status = "all"` lookup misses every Exited
    // container. The job path (`handle_job_deployment`) relies on
    // `list_instances("all")` to find its finished container and converge to
    // Completed; without exited containers it sees zero instances and recreates
    // one every tick forever (a pg_dump job looping thousands of times). A
    // previous change tied `all` to the filter, which silently reintroduced
    // exactly that unbounded loop.
    ListContainersOptionsBuilder::new().all(true).build()
}

/// Whether a container counts as a live instance for the given filter.
///
/// `active` = running or restarting. We deliberately drop `created`: a
/// container stuck in `created` (Docker accepted the spec but `start` failed —
/// e.g. the OCI runtime can't exec the binary) is *not* a live instance.
/// Counting it as active masked the failure — the scheduler saw
/// `current_count == target_count`, skipped the retry path, and the failure was
/// never counted. With it excluded, the next pass sees 0 instances, counts the
/// failure and retries on the backoff curve like any other crash loop.
fn matches_status(state: Option<&ContainerSummaryStateEnum>, status: &str) -> bool {
    match status {
        "all" => true,
        "active" => matches!(
            state,
            Some(ContainerSummaryStateEnum::RUNNING) | Some(ContainerSummaryStateEnum::RESTARTING)
        ),
        // An explicit single state filter (e.g. "exited", "created").
        s => state.map(|st| st.to_string() == s).unwrap_or(false),
    }
}

pub(crate) async fn list_instances(docker: &Docker, id: String, status: &str) -> Vec<String> {
    try_list_instances(docker, &id, status)
        .await
        .unwrap_or_else(|e| {
            debug!("Docker list instances error: {}", e);
            Vec::new()
        })
}

/// Like [`list_instances`], but a failed list call is an error rather than an
/// empty list, for callers that must not mistake one for the other.
pub(crate) async fn try_list_instances(
    docker: &Docker,
    id: &str,
    status: &str,
) -> Result<Vec<String>, bollard::errors::Error> {
    let containers = docker
        .list_containers(Some(build_list_options(status)))
        .await?;
    Ok(containers
        .into_iter()
        .filter(|container| matches_status(container.state.as_ref(), status))
        .filter(|container| {
            container
                .labels
                .as_ref()
                .and_then(|labels| labels.get(super::RING_DEPLOYMENT_LABEL))
                .is_some_and(|deployment_id| deployment_id == id)
        })
        .filter_map(|container| container.id)
        .collect())
}

/// Group running instance ids by deployment in a single host-wide list call,
/// instead of one `list_containers` per deployment. Only deployments in
/// `wanted` are kept. This is the bulk path behind the deployment listing: with
/// many deployments it collapses N full container lists into one.
pub(crate) async fn list_running_instances_grouped(
    docker: &Docker,
    wanted: &[String],
) -> std::collections::HashMap<String, Vec<String>> {
    use std::collections::{HashMap, HashSet};

    let wanted: HashSet<&str> = wanted.iter().map(String::as_str).collect();
    let mut grouped: HashMap<String, Vec<String>> = HashMap::new();

    let options = build_list_options("running");
    match docker.list_containers(Some(options)).await {
        Ok(containers) => {
            for container in containers {
                if matches_status(container.state.as_ref(), "running")
                    && let Some(labels) = &container.labels
                    && let Some(deployment_id) = labels.get(super::RING_DEPLOYMENT_LABEL)
                    && wanted.contains(deployment_id.as_str())
                    && let Some(container_id) = &container.id
                {
                    grouped
                        .entry(deployment_id.clone())
                        .or_default()
                        .push(container_id.clone());
                }
            }
        }
        Err(e) => debug!("Docker list instances (grouped) error: {}", e),
    }

    grouped
}

/// Whether a container is live (`Some(true)`), has ended (`Some(false)`), or is
/// on its way out and belongs to neither (`None`).
///
/// A container stuck in `created` has ended: Docker accepted the spec but it
/// never ran, and counting it as live would hide the failure.
fn liveness(state: Option<&ContainerSummaryStateEnum>) -> Option<bool> {
    match state? {
        ContainerSummaryStateEnum::RUNNING
        | ContainerSummaryStateEnum::RESTARTING
        | ContainerSummaryStateEnum::PAUSED => Some(true),
        ContainerSummaryStateEnum::EXITED
        | ContainerSummaryStateEnum::DEAD
        | ContainerSummaryStateEnum::CREATED
        | ContainerSummaryStateEnum::STOPPED => Some(false),
        ContainerSummaryStateEnum::STOPPING
        | ContainerSummaryStateEnum::REMOVING
        | ContainerSummaryStateEnum::EMPTY => None,
    }
}

/// The containers of a deployment split into live and ended ones, in a single
/// list call.
pub(crate) async fn list_live_and_ended(
    docker: &Docker,
    id: &str,
) -> Result<(Vec<String>, Vec<String>), bollard::errors::Error> {
    let mut live = Vec::new();
    let mut ended = Vec::new();

    let containers = docker
        .list_containers(Some(build_list_options("all")))
        .await?;
    for container in containers {
        if let Some(labels) = &container.labels
            && labels.get(super::RING_DEPLOYMENT_LABEL).map(String::as_str) == Some(id)
            && let Some(container_id) = container.id
        {
            match liveness(container.state.as_ref()) {
                Some(true) => live.push(container_id),
                Some(false) => ended.push(container_id),
                None => {}
            }
        }
    }

    Ok((live, ended))
}

pub(crate) async fn list_instances_with_names(
    docker: &Docker,
    id: String,
    status: &str,
) -> Vec<(String, String)> {
    let options = build_list_options(status);
    let mut instances = Vec::new();

    match docker.list_containers(Some(options)).await {
        Ok(containers) => {
            for container in containers {
                if matches_status(container.state.as_ref(), status)
                    && let Some(labels) = &container.labels
                    && let Some(deployment_id) = labels.get(super::RING_DEPLOYMENT_LABEL)
                    && deployment_id == &id
                    && let Some(container_id) = &container.id
                {
                    let name = container
                        .names
                        .as_ref()
                        .and_then(|names| names.first())
                        .map(|n| n.trim_start_matches('/').to_string())
                        .unwrap_or_else(|| container_id.chars().take(12).collect());
                    instances.push((container_id.clone(), name));
                }
            }
        }
        Err(e) => debug!("Docker list instances error: {}", e),
    }

    instances
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn liveness_splits_live_from_ended() {
        use ContainerSummaryStateEnum::*;
        for state in [RUNNING, RESTARTING, PAUSED] {
            assert_eq!(liveness(Some(&state)), Some(true), "{state:?}");
        }
        for state in [EXITED, DEAD, CREATED] {
            assert_eq!(liveness(Some(&state)), Some(false), "{state:?}");
        }
        for state in [STOPPING, REMOVING, EMPTY] {
            assert_eq!(liveness(Some(&state)), None, "{state:?}");
        }
        assert_eq!(liveness(None), None);
    }

    #[test]
    fn active_counts_running_and_restarting() {
        assert!(matches_status(
            Some(&ContainerSummaryStateEnum::RUNNING),
            "active"
        ));
        assert!(matches_status(
            Some(&ContainerSummaryStateEnum::RESTARTING),
            "active"
        ));
    }

    #[test]
    fn active_excludes_created_and_exited() {
        // A `created` container (start failed) is NOT a live instance — this is
        // the exclusion that lets the scheduler count the failure and retry
        // instead of treating it as healthy.
        assert!(!matches_status(
            Some(&ContainerSummaryStateEnum::CREATED),
            "active"
        ));
        assert!(!matches_status(
            Some(&ContainerSummaryStateEnum::EXITED),
            "active"
        ));
        assert!(!matches_status(None, "active"));
    }

    #[test]
    fn all_matches_any_state() {
        assert!(matches_status(
            Some(&ContainerSummaryStateEnum::CREATED),
            "all"
        ));
        assert!(matches_status(None, "all"));
    }

    #[test]
    fn explicit_state_filter_matches_by_name() {
        assert!(matches_status(
            Some(&ContainerSummaryStateEnum::EXITED),
            "exited"
        ));
        assert!(!matches_status(
            Some(&ContainerSummaryStateEnum::RUNNING),
            "exited"
        ));
        assert!(!matches_status(None, "exited"));
    }

    // Regression guard for the unbounded job-recreation loop: the Docker list
    // flag MUST be `all = true` for EVERY filter, including "all". With it tied
    // to the filter, `list_instances("all")` returned running containers only,
    // so a finished (Exited) job container was invisible — `handle_job_deployment`
    // then saw zero instances and recreated one every tick, forever (thousands
    // of pg_dump containers piled up in production). Listing is exhaustive;
    // `matches_status` does the state filtering client-side.
    #[test]
    fn list_options_always_request_all_states() {
        for filter in ["all", "active", "running", "exited", "created"] {
            assert!(
                build_list_options(filter).all,
                "build_list_options({filter:?}) must set all=true so exited containers are visible",
            );
        }
    }
}
