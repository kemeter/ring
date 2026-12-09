use crate::api::dto::deployment::DeploymentVolume;
use crate::models::config::Config;
use crate::models::secret::Secret;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ResolvedMount {
    Bind {
        source: String,
        destination: String,
        read_only: bool,
    },
    Named {
        name: String,
        destination: String,
        read_only: bool,
        driver: String,
    },
    Content {
        content: String,
        destination: String,
        /// Set for a config volume declared with `on_change: live`: the index
        /// of the volume in the deployment, which names the file the runtime
        /// keeps at a stable path (see [`live_config_path`]) so a config update
        /// can rewrite it under the running instances. `None` for everything
        /// else, which keeps the content-addressed file it has always had.
        live_slot: Option<usize>,
    },
}

/// What happens to the running instances when a config they mount changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum OnChange {
    /// Nothing: the new content is picked up by the next deployment.
    #[default]
    None,
    /// Rewrite the mounted file in place, under the running instances.
    Live,
    /// Redeploy, rolling when the deployment allows it.
    Rollout,
}

impl OnChange {
    pub fn is_none(&self) -> bool {
        matches!(self, OnChange::None)
    }
}

/// Signal sent to an instance's main process after its config was rewritten
/// live, for applications that reload on a signal rather than by watching the
/// file. Limited to the signals applications use for that purpose: a
/// terminating signal here would turn a config edit into an outage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub enum ReloadSignal {
    #[serde(rename = "SIGHUP")]
    Hup,
    #[serde(rename = "SIGUSR1")]
    Usr1,
    #[serde(rename = "SIGUSR2")]
    Usr2,
}

impl ReloadSignal {
    pub fn as_str(&self) -> &'static str {
        match self {
            ReloadSignal::Hup => "SIGHUP",
            ReloadSignal::Usr1 => "SIGUSR1",
            ReloadSignal::Usr2 => "SIGUSR2",
        }
    }
}

/// Host path of the file backing a live config volume.
///
/// It depends only on the deployment and the volume's position, never on the
/// content, so every rewrite lands on the file the instances already mount. The
/// file must be rewritten in place: a bind-mounted file is pinned to its inode,
/// and replacing it with `rename(2)` would leave the instances on the old one.
pub fn live_config_path(deployment_id: &str, slot: usize) -> String {
    crate::runtime::config_files::deployment_dir(deployment_id)
        .join(format!("live-{}", slot))
        .to_string_lossy()
        .into_owned()
}

/// Create the file backing a live config volume if it does not exist yet, and
/// return its path.
///
/// Only the first instance creates it; after that the file belongs to the
/// config update, which rewrites it in place. `content` was read at the start
/// of a scheduler cycle, so writing it over an existing file could put back a
/// config an update replaced in the meantime. The check and the creation are
/// one step (`O_EXCL`), so a concurrent writer that created the file first
/// always wins.
pub async fn create_live_config(
    deployment_id: &str,
    slot: usize,
    content: &str,
) -> std::io::Result<String> {
    use tokio::io::AsyncWriteExt;

    crate::runtime::config_files::ensure_deployment_dir(deployment_id).await?;
    let path = live_config_path(deployment_id, slot);
    match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .await
    {
        // `write_all` on a tokio file can return while the bytes are still
        // queued for a background thread; only `flush` waits for them. Without
        // it the write could land after a config update rewrote the file, and
        // put the older content back.
        Ok(mut file) => {
            file.write_all(content.as_bytes()).await?;
            file.flush().await?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    Ok(path)
}

/// Whether `name` is a valid named-volume name: the shape `POST /volumes`
/// accepts, a single path component that cannot climb out of its directory.
/// Required of new deployments.
pub(crate) fn is_volume_name(name: &str) -> bool {
    use crate::api::action::volume::validation::{
        VOLUME_NAME_MAX, VOLUME_NAME_MIN, VOLUME_NAME_PATTERN,
    };
    (VOLUME_NAME_MIN..=VOLUME_NAME_MAX).contains(&(name.len() as u64))
        && VOLUME_NAME_PATTERN.is_match(name)
}

/// Whether `part` is safe as one component of a host path: not empty, not `.`
/// or `..`, and without `/` or NUL. What a stored deployment's volume name or
/// namespace must be, whatever stricter rule the API applies to new ones, so
/// a deployment made before those rules still starts.
pub(crate) fn is_path_component(part: &str) -> bool {
    !part.is_empty() && part != "." && part != ".." && !part.contains(['/', '\0'])
}

/// Whether `destination` is an absolute path in the instance without control
/// characters, so it reads as one path wherever Ring writes it.
pub(crate) fn is_valid_destination(destination: &str) -> bool {
    destination.starts_with('/')
        && !destination.chars().any(char::is_control)
        && destination.len() <= 4096
}

pub fn resolve_volumes(
    volumes_json: &str,
    configs: &HashMap<String, Config>,
    secrets: &HashMap<String, Secret>,
) -> Result<Vec<ResolvedMount>, String> {
    let volumes: Vec<DeploymentVolume> = serde_json::from_str(volumes_json)
        .map_err(|e| format!("Failed to parse volumes: {}", e))?;

    let mut resolved = Vec::new();

    for (index, volume) in volumes.into_iter().enumerate() {
        // The API checks it for new deployments; a stored one may predate that.
        if !is_valid_destination(&volume.destination) {
            return Err(format!(
                "volume {} has an invalid destination: it must be an absolute path without control characters",
                index
            ));
        }
        let mount = match volume.r#type.as_str() {
            "bind" => {
                let source = volume.source.ok_or("Bind volume requires a source")?;
                ResolvedMount::Bind {
                    source,
                    destination: volume.destination,
                    read_only: volume.permission == "ro",
                }
            }
            "volume" => {
                let name = volume.source.ok_or("Named volume requires a source")?;
                // The name becomes a path component on the host (a directory
                // or image under the namespace's volume directory): one with a
                // `/` or `..` would reach outside it. The API refuses those;
                // this also covers deployments stored before it did.
                if !is_path_component(&name) {
                    return Err(format!(
                        "named volume '{}' is not a valid volume name",
                        name
                    ));
                }
                ResolvedMount::Named {
                    name,
                    destination: volume.destination,
                    read_only: volume.permission == "ro",
                    driver: volume.driver,
                }
            }
            "config" => {
                let config_name = volume
                    .source
                    .as_ref()
                    .ok_or("Config volume requires a source")?;

                let config = configs
                    .get(config_name)
                    .ok_or(format!("Config '{}' not found", config_name))?;

                let config_data: HashMap<String, String> = serde_json::from_str(&config.data)
                    .map_err(|e| format!("Failed to parse config data: {}", e))?;

                let key = volume
                    .key
                    .as_ref()
                    .ok_or("Missing 'key' field for config volume")?;

                let content = config_data
                    .get(key)
                    .ok_or(format!(
                        "Key '{}' not found in config '{}'",
                        key, config_name
                    ))?
                    .clone();

                ResolvedMount::Content {
                    content,
                    destination: volume.destination,
                    live_slot: (volume.on_change == OnChange::Live).then_some(index),
                }
            }
            "secret" => {
                // A secret is a single opaque string — there is no `key:`,
                // its whole decrypted value becomes the file contents. The
                // mount is always read-only: containers should never write
                // back into a secret.
                let secret_name = volume
                    .source
                    .as_ref()
                    .ok_or("Secret volume requires a source")?;

                let secret = secrets
                    .get(secret_name)
                    .ok_or(format!("Secret '{}' not found", secret_name))?;

                let content = secret
                    .get_decrypted_value()
                    .map_err(|e| format!("Failed to decrypt secret '{}': {}", secret_name, e))?;

                ResolvedMount::Content {
                    content,
                    destination: volume.destination,
                    live_slot: None,
                }
            }
            other => return Err(format!("Unknown volume type '{}'", other)),
        };
        resolved.push(mount);
    }

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::secret::{encrypt_value, set_test_key};

    fn make_config(name: &str, data: &str) -> Config {
        Config {
            id: "test-id".to_string(),
            created_at: "2024-01-01".to_string(),
            updated_at: None,
            namespace: "default".to_string(),
            name: name.to_string(),
            data: data.to_string(),
            labels: "{}".to_string(),
        }
    }

    fn make_secret(name: &str, plaintext: &str) -> Secret {
        set_test_key();
        Secret {
            id: "test-secret-id".to_string(),
            created_at: "2024-01-01".to_string(),
            updated_at: None,
            namespace: "default".to_string(),
            name: name.to_string(),
            value: encrypt_value(plaintext),
        }
    }

    #[test]
    fn resolve_bind_volume() {
        let json = r#"[{"type":"bind","source":"/host/path","destination":"/container/path","driver":"local","permission":"ro"}]"#;
        let result = resolve_volumes(json, &HashMap::new(), &HashMap::new()).unwrap();

        assert_eq!(result.len(), 1);
        match &result[0] {
            ResolvedMount::Bind {
                source,
                destination,
                read_only,
            } => {
                assert_eq!(source, "/host/path");
                assert_eq!(destination, "/container/path");
                assert!(read_only);
            }
            _ => panic!("Expected Bind mount"),
        }
    }

    #[test]
    fn resolve_bind_volume_rw() {
        let json = r#"[{"type":"bind","source":"/data","destination":"/app/data","driver":"local","permission":"rw"}]"#;
        let result = resolve_volumes(json, &HashMap::new(), &HashMap::new()).unwrap();

        match &result[0] {
            ResolvedMount::Bind { read_only, .. } => assert!(!read_only),
            _ => panic!("Expected Bind mount"),
        }
    }

    #[test]
    fn resolve_named_volume() {
        let json = r#"[{"type":"volume","source":"my-data","destination":"/data","driver":"local","permission":"rw"}]"#;
        let result = resolve_volumes(json, &HashMap::new(), &HashMap::new()).unwrap();

        assert_eq!(result.len(), 1);
        match &result[0] {
            ResolvedMount::Named {
                name,
                destination,
                read_only,
                driver,
            } => {
                assert_eq!(name, "my-data");
                assert_eq!(destination, "/data");
                assert!(!read_only);
                assert_eq!(driver, "local");
            }
            _ => panic!("Expected Named mount"),
        }
    }

    #[test]
    fn resolve_named_volume_with_nfs_driver() {
        let json = r#"[{"type":"volume","source":"shared","destination":"/mnt","driver":"nfs","permission":"ro"}]"#;
        let result = resolve_volumes(json, &HashMap::new(), &HashMap::new()).unwrap();

        match &result[0] {
            ResolvedMount::Named {
                driver, read_only, ..
            } => {
                assert_eq!(driver, "nfs");
                assert!(read_only);
            }
            _ => panic!("Expected Named mount"),
        }
    }

    #[test]
    fn resolve_config_volume() {
        let mut configs = HashMap::new();
        configs.insert(
            "nginx-config".to_string(),
            make_config("nginx-config", r#"{"nginx.conf":"server { listen 80; }"}"#),
        );

        let json = r#"[{"type":"config","source":"nginx-config","key":"nginx.conf","destination":"/etc/nginx/nginx.conf","driver":"local","permission":"ro"}]"#;
        let result = resolve_volumes(json, &configs, &HashMap::new()).unwrap();

        assert_eq!(result.len(), 1);
        match &result[0] {
            ResolvedMount::Content {
                content,
                destination,
                live_slot,
            } => {
                assert_eq!(content, "server { listen 80; }");
                assert_eq!(destination, "/etc/nginx/nginx.conf");
                assert_eq!(*live_slot, None);
            }
            _ => panic!("Expected Content mount"),
        }
    }

    #[test]
    fn resolve_config_not_found() {
        let json = r#"[{"type":"config","source":"missing","key":"file","destination":"/etc/conf","driver":"local","permission":"ro"}]"#;
        let err = resolve_volumes(json, &HashMap::new(), &HashMap::new()).unwrap_err();
        assert!(err.contains("Config 'missing' not found"));
    }

    #[test]
    fn resolve_config_key_not_found() {
        let mut configs = HashMap::new();
        configs.insert(
            "my-config".to_string(),
            make_config("my-config", r#"{"other-key":"value"}"#),
        );

        let json = r#"[{"type":"config","source":"my-config","key":"missing-key","destination":"/etc/conf","driver":"local","permission":"ro"}]"#;
        let err = resolve_volumes(json, &configs, &HashMap::new()).unwrap_err();
        assert!(err.contains("Key 'missing-key' not found"));
    }

    #[test]
    fn resolve_unknown_volume_type() {
        let json = r#"[{"type":"tmpfs","source":"x","destination":"/tmp","driver":"local","permission":"rw"}]"#;
        let err = resolve_volumes(json, &HashMap::new(), &HashMap::new()).unwrap_err();
        assert!(err.contains("Unknown volume type 'tmpfs'"));
    }

    #[test]
    fn resolve_bind_missing_source() {
        let json = r#"[{"type":"bind","destination":"/data","driver":"local","permission":"rw"}]"#;
        let err = resolve_volumes(json, &HashMap::new(), &HashMap::new()).unwrap_err();
        assert!(err.contains("Bind volume requires a source"));
    }

    #[test]
    fn resolve_multiple_volumes() {
        let mut configs = HashMap::new();
        configs.insert(
            "app-config".to_string(),
            make_config("app-config", r#"{"app.toml":"[server]\nport = 8080"}"#),
        );

        let json = r#"[
            {"type":"bind","source":"/var/log","destination":"/logs","driver":"local","permission":"rw"},
            {"type":"volume","source":"db-data","destination":"/data","driver":"local","permission":"rw"},
            {"type":"config","source":"app-config","key":"app.toml","destination":"/etc/app.toml","driver":"local","permission":"ro"}
        ]"#;
        let result = resolve_volumes(json, &configs, &HashMap::new()).unwrap();

        assert_eq!(result.len(), 3);
        assert!(matches!(result[0], ResolvedMount::Bind { .. }));
        assert!(matches!(result[1], ResolvedMount::Named { .. }));
        assert!(matches!(result[2], ResolvedMount::Content { .. }));
    }

    #[test]
    fn resolve_empty_volumes() {
        let result = resolve_volumes("[]", &HashMap::new(), &HashMap::new()).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn resolve_secret_volume() {
        let mut secrets = HashMap::new();
        secrets.insert(
            "api-token".to_string(),
            make_secret("api-token", "s3cr3t-bearer-token"),
        );

        let json = r#"[{"type":"secret","source":"api-token","destination":"/run/secrets/api-token","driver":"local","permission":"ro"}]"#;
        let result = resolve_volumes(json, &HashMap::new(), &secrets).unwrap();

        assert_eq!(result.len(), 1);
        match &result[0] {
            ResolvedMount::Content {
                content,
                destination,
                live_slot,
            } => {
                assert_eq!(content, "s3cr3t-bearer-token");
                assert_eq!(destination, "/run/secrets/api-token");
                assert_eq!(*live_slot, None);
            }
            _ => panic!("Expected Content mount for secret"),
        }
    }

    #[test]
    fn resolve_secret_not_found() {
        let json = r#"[{"type":"secret","source":"missing","destination":"/run/secrets/x","driver":"local","permission":"ro"}]"#;
        let err = resolve_volumes(json, &HashMap::new(), &HashMap::new()).unwrap_err();
        assert!(err.contains("Secret 'missing' not found"));
    }

    #[test]
    fn resolve_secret_missing_source() {
        let json = r#"[{"type":"secret","destination":"/run/secrets/x","driver":"local","permission":"ro"}]"#;
        let err = resolve_volumes(json, &HashMap::new(), &HashMap::new()).unwrap_err();
        assert!(err.contains("Secret volume requires a source"));
    }

    #[test]
    fn resolve_secret_alongside_config() {
        let mut configs = HashMap::new();
        configs.insert(
            "app-config".to_string(),
            make_config("app-config", r#"{"app.toml":"[server]"}"#),
        );
        let mut secrets = HashMap::new();
        secrets.insert("db-token".to_string(), make_secret("db-token", "deadbeef"));

        let json = r#"[
            {"type":"config","source":"app-config","key":"app.toml","destination":"/etc/app.toml","driver":"local","permission":"ro"},
            {"type":"secret","source":"db-token","destination":"/run/secrets/db-token","driver":"local","permission":"ro"}
        ]"#;
        let result = resolve_volumes(json, &configs, &secrets).unwrap();

        assert_eq!(result.len(), 2);
        match &result[1] {
            ResolvedMount::Content { content, .. } => assert_eq!(content, "deadbeef"),
            _ => panic!("Expected Content mount"),
        }
    }

    fn live_test_configs() -> HashMap<String, Config> {
        let mut configs = HashMap::new();
        configs.insert(
            "app-config".to_string(),
            make_config("app-config", r#"{"app.yaml":"level: debug"}"#),
        );
        configs
    }

    #[test]
    fn resolve_live_config_volume_carries_its_slot() {
        // The slot is the volume's position, so the bind volume before it
        // pushes the live config to slot 1.
        let json = r#"[
            {"type":"bind","source":"/data","destination":"/data","driver":"local","permission":"ro"},
            {"type":"config","source":"app-config","key":"app.yaml","destination":"/etc/app.yaml","driver":"local","permission":"ro","on_change":"live"}
        ]"#;
        let result = resolve_volumes(json, &live_test_configs(), &HashMap::new()).unwrap();

        match &result[1] {
            ResolvedMount::Content { live_slot, .. } => assert_eq!(*live_slot, Some(1)),
            _ => panic!("Expected Content mount"),
        }
    }

    #[test]
    fn resolve_rollout_config_volume_has_no_live_slot() {
        let json = r#"[{"type":"config","source":"app-config","key":"app.yaml","destination":"/etc/app.yaml","driver":"local","permission":"ro","on_change":"rollout"}]"#;
        let result = resolve_volumes(json, &live_test_configs(), &HashMap::new()).unwrap();

        match &result[0] {
            ResolvedMount::Content { live_slot, .. } => assert_eq!(*live_slot, None),
            _ => panic!("Expected Content mount"),
        }
    }

    #[test]
    fn live_config_path_depends_only_on_deployment_and_slot() {
        assert_eq!(
            std::path::PathBuf::from(live_config_path("dep-1", 2)),
            crate::runtime::config_files::deployment_dir("dep-1").join("live-2")
        );
    }

    #[test]
    fn reload_signal_serializes_as_the_signal_name() {
        let signal: ReloadSignal = serde_json::from_str(r#""SIGUSR2""#).unwrap();
        assert_eq!(signal, ReloadSignal::Usr2);
        assert_eq!(signal.as_str(), "SIGUSR2");
        assert!(serde_json::from_str::<ReloadSignal>(r#""SIGKILL""#).is_err());
    }

    #[test]
    fn a_stored_named_volume_that_climbs_out_is_refused_at_resolution() {
        for name in ["../../../etc", "a/b", ".."] {
            let volumes = serde_json::json!([{
                "type": "volume", "source": name, "destination": "/data",
                "driver": "local", "permission": "rw"
            }])
            .to_string();
            let result = resolve_volumes(&volumes, &HashMap::new(), &HashMap::new());
            assert!(result.is_err(), "{name}: {result:?}");
        }
        // A name valid before the API's stricter rule still resolves.
        for name in ["data", "x", "MixedCase"] {
            let ok = serde_json::json!([{
                "type": "volume", "source": name, "destination": "/data",
                "driver": "local", "permission": "rw"
            }])
            .to_string();
            assert!(
                resolve_volumes(&ok, &HashMap::new(), &HashMap::new()).is_ok(),
                "{name}"
            );
        }
    }

    #[test]
    fn a_stored_relative_or_control_character_destination_is_refused_at_resolution() {
        for destination in ["data", "/data\nx", ""] {
            let volumes = serde_json::json!([{
                "type": "volume", "source": "data", "destination": destination,
                "driver": "local", "permission": "rw"
            }])
            .to_string();
            assert!(
                resolve_volumes(&volumes, &HashMap::new(), &HashMap::new()).is_err(),
                "{destination:?}"
            );
        }
    }

    #[test]
    fn path_components_cannot_climb_out() {
        for bad in ["", ".", "..", "a/b", "/abs", "nul\0"] {
            assert!(!is_path_component(bad), "{bad:?}");
        }
        for good in ["x", "tenant-a", "My.Volume"] {
            assert!(is_path_component(good), "{good}");
        }
    }
}
