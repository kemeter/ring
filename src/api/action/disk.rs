use crate::api::json::ApiJson;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path as FsPath, PathBuf};

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::{
    Json,
    http::{StatusCode, header},
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::auth::{Auth, require_namespace};
use crate::api::server::AppState;
use crate::config::server::ServerConfig;
use crate::hypervisor::{image::VmImage, persistent_disk};
use crate::models::deployments::{self, Deployment, DeploymentStatus};
use crate::models::security_level::AdmittedImage;
use crate::runtime::cloud_hypervisor::CloudHypervisorRuntimeConfig;
use crate::runtime::firecracker::FirecrackerRuntimeConfig;

type Result<T> = std::result::Result<T, DiskError>;

pub(crate) struct DiskError(Box<Response>);

impl DiskError {
    fn new(status: StatusCode, detail: &'static str) -> Self {
        Self(Box::new(
            (
                status,
                [(header::CONTENT_TYPE, "application/problem+json")],
                Json(json!({
                    "type": "about:blank",
                    "title": status.canonical_reason(),
                    "status": status.as_u16(),
                    "detail": detail
                })),
            )
                .into_response(),
        ))
    }

    fn internal(error: impl std::fmt::Display) -> Self {
        error!("VM disk operation failed: {error}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "VM disk operation failed.",
        )
    }

    fn conflict(detail: &'static str) -> Self {
        Self::new(StatusCode::CONFLICT, detail)
    }
}

impl IntoResponse for DiskError {
    fn into_response(self) -> Response {
        *self.0
    }
}

impl From<io::Error> for DiskError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::new(
                StatusCode::NOT_FOUND,
                "Disk or storage directory not found.",
            ),
            io::ErrorKind::AlreadyExists => Self::conflict("A disk with this name already exists."),
            _ => Self::internal(error),
        }
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateDisk {
    name: String,
    size_bytes: u64,
    base_image: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResizeDisk {
    size_bytes: u64,
}

#[derive(Serialize, utoipa::ToSchema)]
struct Disk {
    name: String,
    #[schema(value_type = String)]
    path: PathBuf,
    size_bytes: u64,
    deployments: Vec<String>,
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 63
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(DiskError::new(
            StatusCode::BAD_REQUEST,
            "Names must be 1–63 ASCII letters, digits, hyphens or underscores, starting with a letter or digit.",
        ));
    }
    Ok(())
}

fn validate_size(size: u64) -> Result<()> {
    if size == 0 || size > i64::MAX as u64 {
        return Err(DiskError::new(
            StatusCode::BAD_REQUEST,
            "Size must be a positive number of bytes within the supported file size range.",
        ));
    }
    Ok(())
}

fn configured_dir(path: Option<&FsPath>) -> Result<PathBuf> {
    let path = path.ok_or_else(|| {
        DiskError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "VM disk storage is not configured.",
        )
    })?;
    if !path.is_absolute() {
        return Err(DiskError::internal(
            "configured disk directories must be absolute",
        ));
    }
    let path = fs::canonicalize(path)?;
    if !path.is_dir() {
        return Err(DiskError::internal(
            "configured disk storage is not a directory",
        ));
    }
    Ok(path)
}

fn namespace_dir(config: &ServerConfig, auth: &Auth, namespace: &str) -> Result<PathBuf> {
    require_namespace(&auth.source, namespace).map_err(|response| DiskError(Box::new(response)))?;
    validate_name(namespace)?;
    let dir = configured_dir(config.disks.root.as_deref())?.join(namespace);
    if !fs::symlink_metadata(&dir)?.is_dir() {
        return Err(DiskError::new(
            StatusCode::NOT_FOUND,
            "Namespace storage directory not found.",
        ));
    }
    Ok(dir)
}

fn disk_path(dir: &FsPath, name: &str) -> PathBuf {
    dir.join(format!("{name}.raw"))
}

fn open_disk(path: &FsPath, writable: bool) -> Result<File> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(DiskError::conflict(
            "Disk must be a regular file with one link.",
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let opened = file.metadata()?;
    if opened.dev() != meta.dev() || opened.ino() != meta.ino() || opened.nlink() != 1 {
        return Err(DiskError::conflict(
            "Disk changed while it was being opened.",
        ));
    }
    Ok(file)
}

fn references<'a>(deployments: &'a [Deployment], path: &FsPath) -> Vec<&'a Deployment> {
    let id = persistent_disk::disk_id(path).ok();
    deployments
        .iter()
        .filter(|deployment| {
            deployment.status != DeploymentStatus::Deleted
                && matches!(
                    deployment.runtime.as_str(),
                    "cloud-hypervisor" | "firecracker"
                )
                && (FsPath::new(&deployment.image) == path
                    || id.is_some_and(|id| {
                        persistent_disk::disk_id(FsPath::new(&deployment.image)).ok() == Some(id)
                    }))
        })
        .collect()
}

fn output(
    namespace: &str,
    name: String,
    path: PathBuf,
    size_bytes: u64,
    deployments: &[Deployment],
) -> Disk {
    Disk {
        name,
        size_bytes,
        deployments: references(deployments, &path)
            .into_iter()
            .filter(|deployment| deployment.namespace == namespace)
            .map(|deployment| deployment.id.clone())
            .collect(),
        path,
    }
}

fn ensure_detached(config: &ServerConfig, path: &FsPath, file: &File) -> Result<()> {
    let meta = file.metadata()?;
    let id = persistent_disk::DiskId::File {
        dev: meta.dev(),
        ino: meta.ino(),
    };
    let runtime = &config.runtime;
    let ch = CloudHypervisorRuntimeConfig::from_user_config(&runtime.cloud_hypervisor);
    let fc = FirecrackerRuntimeConfig::from_user_config(&runtime.firecracker);
    for (dir, extension) in [(&ch.socket_dir, ".raw"), (&fc.socket_dir, ".ext4")] {
        if persistent_disk::in_use(FsPath::new(dir), id, extension).map_err(DiskError::internal)? {
            return Err(DiskError::conflict("Disk is attached to a VM."));
        }
        // Keep Ring's instance files outside the disk API.
        if fs::canonicalize(dir).is_ok_and(|dir| path.starts_with(dir)) {
            return Err(DiskError::conflict(
                "Disk storage overlaps a VM socket directory.",
            ));
        }
    }
    Ok(())
}

async fn deployments(state: &AppState) -> Result<Vec<Deployment>> {
    deployments::find_all(&state.connection, Default::default())
        .await
        .map_err(DiskError::internal)
}

#[utoipa::path(
    get,
    path = "/disks/{namespace}",
    operation_id = "listDisks",
    tag = "disks",
    params(
        ("namespace" = String, Path),
    ),
    responses(
        (status = 200, description = "The namespace's disks", body = Vec<crate::api::action::disk::Disk>),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
    ),
)]
pub(crate) async fn list(
    Path(namespace): Path<String>,
    State(state): State<AppState>,
    auth: Auth,
) -> Result<impl IntoResponse> {
    let dir = namespace_dir(&state.configuration.server, &auth, &namespace)?;
    let deployments = deployments(&state).await?;
    let mut disks = Vec::new();
    let _guard = persistent_disk::lock()?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.strip_suffix(".raw"))
            .map(str::to_owned)
        else {
            continue;
        };
        let meta = entry.metadata()?;
        if validate_name(&name).is_ok() && meta.is_file() && meta.nlink() == 1 {
            disks.push(output(&namespace, name, path, meta.len(), &deployments));
        }
    }
    disks.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(disks))
}

/// Publish a complete disk without replacing an existing filesystem entry.
fn publish(source: &FsPath, target: &FsPath) -> io::Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())?;
    let target = CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL-terminated and live for the duration of the syscall.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct StagedDisk(PathBuf);

impl Drop for StagedDisk {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[utoipa::path(
    post,
    path = "/disks/{namespace}",
    operation_id = "createDisk",
    tag = "disks",
    params(
        ("namespace" = String, Path),
    ),
    request_body = crate::api::action::disk::CreateDisk,
    responses(
        (status = 201, description = "The disk", body = crate::api::action::disk::Disk),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
        (status = 409, description = "A disk of that name exists"),
        (status = 400, description = "The body is not JSON", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 413, description = "The body is over 2 MiB", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 415, description = "The `Content-Type` is not JSON", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 422, description = "A field is missing, invalid or unknown", body = crate::api::validation::Problem, content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn create(
    Path(namespace): Path<String>,
    State(state): State<AppState>,
    auth: Auth,
    ApiJson(input): ApiJson<CreateDisk>,
) -> Result<impl IntoResponse> {
    let config = &state.configuration.server;
    let dir = namespace_dir(config, &auth, &namespace)?;
    validate_name(&input.name)?;
    validate_size(input.size_bytes)?;
    let path = disk_path(&dir, &input.name);
    if path.symlink_metadata().is_ok() {
        return Err(DiskError::conflict("A disk with this name already exists."));
    }

    let stage = StagedDisk(dir.join(format!(".disk-{}", uuid::Uuid::new_v4())));
    if let Some(base) = &input.base_image {
        validate_name(base)?;
        let base_dir = configured_dir(config.disks.base_images.as_deref())?;
        let root = configured_dir(config.disks.root.as_deref())?;
        if base_dir.starts_with(&root) || root.starts_with(&base_dir) {
            return Err(DiskError::internal(
                "base images and managed disk directories must be separate",
            ));
        }
        let base = disk_path(&base_dir, base);
        let source_size = open_disk(&base, false)?.metadata()?.len();
        if source_size > input.size_bytes {
            return Err(DiskError::conflict(
                "Requested size is smaller than the base image.",
            ));
        }
        let source = VmImage::open(
            base.to_str()
                .ok_or_else(|| DiskError::internal("invalid base image path"))?,
            &AdmittedImage::At(base.clone()),
        )
        .map_err(DiskError::internal)?;
        source
            .copy_to(&stage.0)
            .await
            .map_err(DiskError::internal)?;
    } else {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&stage.0)?;
    }

    let _guard = persistent_disk::lock()?;
    let file = open_disk(&stage.0, true)?;
    ensure_detached(config, &path, &file)?;
    if file.metadata()?.len() > input.size_bytes {
        return Err(DiskError::conflict(
            "Requested size is smaller than the base image.",
        ));
    }
    file.set_len(input.size_bytes)?;
    file.sync_all()?;
    publish(&stage.0, &path)?;
    File::open(dir)?.sync_all()?;
    Ok((
        StatusCode::CREATED,
        Json(output(&namespace, input.name, path, input.size_bytes, &[])),
    ))
}

#[utoipa::path(
    patch,
    path = "/disks/{namespace}/{name}",
    operation_id = "resizeDisk",
    tag = "disks",
    params(
        ("namespace" = String, Path),
        ("name" = String, Path, description = "Disk file name"),
    ),
    request_body = crate::api::action::disk::ResizeDisk,
    responses(
        (status = 200, description = "The disk", body = crate::api::action::disk::Disk),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
        (status = 404, description = "Not found"),
        (status = 409, description = "A running deployment uses the disk"),
        (status = 400, description = "The body is not JSON", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 413, description = "The body is over 2 MiB", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 415, description = "The `Content-Type` is not JSON", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 422, description = "A field is missing, invalid or unknown", body = crate::api::validation::Problem, content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn resize(
    Path((namespace, name)): Path<(String, String)>,
    State(state): State<AppState>,
    auth: Auth,
    ApiJson(input): ApiJson<ResizeDisk>,
) -> Result<impl IntoResponse> {
    let config = &state.configuration.server;
    let dir = namespace_dir(config, &auth, &namespace)?;
    validate_name(&name)?;
    validate_size(input.size_bytes)?;
    let path = disk_path(&dir, &name);
    let deployments = deployments(&state).await?;
    let _guard = persistent_disk::lock()?;
    let file = open_disk(&path, true)?;
    let previous = file.metadata()?.len();
    if input.size_bytes < previous {
        return Err(DiskError::conflict("A disk can only grow."));
    }
    if input.size_bytes > previous {
        ensure_detached(config, &path, &file)?;
        file.set_len(input.size_bytes)?;
        file.sync_all()?;
    }
    Ok(Json(output(
        &namespace,
        name,
        path,
        input.size_bytes,
        &deployments,
    )))
}

#[utoipa::path(
    delete,
    path = "/disks/{namespace}/{name}",
    operation_id = "deleteDisk",
    tag = "disks",
    params(
        ("namespace" = String, Path),
        ("name" = String, Path, description = "Disk file name"),
    ),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
        (status = 404, description = "Not found"),
        (status = 409, description = "A deployment uses the disk"),
    ),
)]
pub(crate) async fn delete(
    Path((namespace, name)): Path<(String, String)>,
    State(state): State<AppState>,
    auth: Auth,
) -> Result<StatusCode> {
    let config = &state.configuration.server;
    let dir = namespace_dir(config, &auth, &namespace)?;
    validate_name(&name)?;
    let path = disk_path(&dir, &name);
    let deployments = deployments(&state).await?;
    let _guard = persistent_disk::lock()?;
    let file = open_disk(&path, false)?;
    ensure_detached(config, &path, &file)?;
    if !references(&deployments, &path).is_empty() {
        return Err(DiskError::conflict(
            "A deployment still references the disk.",
        ));
    }
    fs::remove_file(path)?;
    File::open(dir)?.sync_all()?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::server::tests::{login, new_test_app_with_config};
    use crate::config::config::Config;
    use axum_test::TestServer;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn manages_raw_disks_and_refuses_to_mutate_attached_disks() {
        let scratch = Scratch(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
        let root = scratch.0.join("disks");
        let disks = root.join("kaptain");
        let bases = scratch.0.join("base-images");
        let ch = scratch.0.join("ch");
        fs::create_dir_all(&disks).unwrap();
        fs::create_dir(&bases).unwrap();
        fs::create_dir(&ch).unwrap();
        fs::write(bases.join("base.raw"), b"guest data").unwrap();

        let mut config = Config::default();
        config.server.disks.root = Some(root);
        config.server.disks.base_images = Some(bases);
        config.server.runtime.cloud_hypervisor.socket_dir = Some(ch.to_str().unwrap().into());
        config.server.runtime.firecracker.socket_dir =
            Some(scratch.0.join("fc").to_str().unwrap().into());
        let (pool, app) = new_test_app_with_config(config).await;
        let token = login(app.clone(), "admin", "changeme").await;
        let mut server = TestServer::new(app);
        server.add_header(header::AUTHORIZATION, format!("Bearer {token}"));

        let (pat, _) = crate::models::token::create(
            &pool,
            crate::api::testing::ADMIN_ID,
            "test-disk-pat",
            crate::models::token::TokenKind::Pat,
            &["disks:read".into(), "disks:write".into()],
            &["other".into()],
            None,
        )
        .await
        .unwrap();
        server.clear_headers();
        server.add_header(header::AUTHORIZATION, format!("Bearer {pat}"));
        server
            .get("/disks/kaptain")
            .await
            .assert_status(StatusCode::FORBIDDEN);
        server.clear_headers();
        server.add_header(header::AUTHORIZATION, format!("Bearer {token}"));

        let create = || {
            server.post("/disks/kaptain").json(&json!({
                "name": "guest", "size_bytes": 4096, "base_image": "base"
            }))
        };
        let resize = |size| {
            server
                .patch("/disks/kaptain/guest")
                .json(&json!({"size_bytes": size}))
        };
        create().await.assert_status(StatusCode::CREATED);
        create().await.assert_status(StatusCode::CONFLICT);
        let path = disks.join("guest.raw");
        assert_eq!(&fs::read(&path).unwrap()[..10], b"guest data");
        let list = server.get("/disks/kaptain").await;
        list.assert_status_ok();
        assert_eq!(list.json::<serde_json::Value>()[0]["size_bytes"], 4096);

        let image = VmImage::open(path.to_str().unwrap(), &AdmittedImage::Any).unwrap();
        let link = ch.join("instance.raw");
        persistent_disk::attach(&image, &link, ".raw").unwrap();
        resize(8192).await.assert_status(StatusCode::CONFLICT);
        server
            .delete("/disks/kaptain/guest")
            .await
            .assert_status(StatusCode::CONFLICT);

        fs::remove_file(link).unwrap();
        resize(1024).await.assert_status(StatusCode::CONFLICT);
        resize(8192).await.assert_status_ok();
        assert_eq!(fs::metadata(&path).unwrap().len(), 8192);
        server
            .delete("/disks/kaptain/guest")
            .await
            .assert_status(StatusCode::NO_CONTENT);
        assert!(!path.exists());
        assert_eq!(
            fs::read(scratch.0.join("base-images/base.raw")).unwrap(),
            b"guest data"
        );
    }
}
