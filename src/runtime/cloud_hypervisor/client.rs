use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use hyperlocal::{UnixConnector, Uri};
use serde::{Deserialize, Serialize};

/// Client for the Cloud Hypervisor REST API over Unix socket.
///
/// Each VM instance runs its own cloud-hypervisor process with its own socket.
/// The socket path is typically: `<socket_dir>/<vm_id>.sock`
pub(crate) struct CloudHypervisorClient {
    socket_path: String,
}

#[derive(Debug, Serialize, Clone)]
pub(crate) struct VmConfig {
    pub payload: PayloadConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<CpuConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemoryConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disks: Option<Vec<DiskConfig>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fs: Option<Vec<FsConfig>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net: Option<Vec<NetConfig>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial: Option<ConsoleConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub console: Option<ConsoleConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vsock: Option<VsockConfig>,
}

#[derive(Debug, Serialize, Clone)]
pub(crate) struct PayloadConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cmdline: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub firmware: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initramfs: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
pub(crate) struct CpuConfig {
    pub boot_vcpus: u32,
    pub max_vcpus: u32,
}

#[derive(Debug, Serialize, Clone)]
pub(crate) struct MemoryConfig {
    pub size: u64,
    /// Required when virtio-fs is attached to the VM. CH refuses to boot
    /// with vhost-user devices unless guest memory is `MAP_SHARED` (or
    /// hugepages). Default `false` matches CH's own default.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
}

#[derive(Debug, Serialize, Clone)]
pub(crate) struct DiskConfig {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readonly: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_type: Option<String>,
}

/// One virtio-fs share attached to the VM. Cloud Hypervisor talks to a running
/// `virtiofsd` over `socket`; the guest sees the share as device `tag` and
/// mounts it with `mount -t virtiofs <tag> <dest>`.
///
/// `num_queues` and `queue_size` are listed as `required` in the CH OpenAPI
/// spec (vmm/src/api/openapi/cloud-hypervisor.yaml in v46.0). Sending the
/// payload without them makes `create_vm` fail and the VM crashloops, which
/// in turn kills the virtiofsd daemons that were spawned for it. CH's CLI
/// defaults are 1 queue / size 1024 — match those.
#[derive(Debug, Serialize, Clone)]
pub(crate) struct FsConfig {
    pub tag: String,
    pub socket: String,
    pub num_queues: u32,
    pub queue_size: u32,
}

#[derive(Debug, Serialize, Clone)]
pub(crate) struct NetConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tap: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mask: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
}

/// Attaches a vhost-vsock device to the VM. The guest sees AF_VSOCK and
/// `ring-agent` (running inside) listens on a well-known port. Ring opens
/// connections from the host to (cid, port) for command health checks.
#[derive(Debug, Serialize, Clone)]
pub(crate) struct VsockConfig {
    pub cid: u32,
    pub socket: String,
}

#[derive(Debug, Serialize, Clone)]
pub(crate) struct ConsoleConfig {
    pub mode: String,
    /// Path to the file CH appends serial output to when `mode == "File"`.
    /// Cloud Hypervisor opens it in append mode and never rotates it; the
    /// caller is responsible for cleanup when the VM is torn down.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct VmInfo {
    pub state: String,
    #[serde(default)]
    #[allow(dead_code)] // Deserialized from the VMM info response; kept for completeness.
    pub config: Option<serde_json::Value>,
}

#[derive(Debug)]
pub(crate) enum ClientError {
    Http(String),
    Api { status: StatusCode, body: String },
    Json(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Http(e) => write!(f, "HTTP error: {}", e),
            ClientError::Api { status, body } => write!(f, "API error ({}): {}", status, body),
            ClientError::Json(e) => write!(f, "JSON error: {}", e),
        }
    }
}

/// How long a call to the Cloud Hypervisor API may take: a query of the VM's
/// state is quick, an action on it (create, boot, shutdown, delete) may take
/// longer on a loaded host, within the scheduler's apply budget. Short in
/// tests, so the timeout test does not wait.
#[cfg(not(test))]
const QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
#[cfg(not(test))]
const ACTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
#[cfg(test)]
const QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
#[cfg(test)]
const ACTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

impl CloudHypervisorClient {
    pub fn new(socket_path: &str) -> Self {
        Self {
            socket_path: socket_path.to_string(),
        }
    }

    /// Every call to the VMM's API is bounded: a socket that accepts and never
    /// answers (a wedged VMM, or a socket that is not Cloud Hypervisor's) must
    /// not hold the caller, which may be the scheduler or a listing request,
    /// forever.
    async fn request(
        &self,
        method: Method,
        endpoint: &str,
        body: Option<String>,
    ) -> Result<String, ClientError> {
        let limit = if method == Method::GET {
            QUERY_TIMEOUT
        } else {
            ACTION_TIMEOUT
        };
        tokio::time::timeout(limit, self.send(method, endpoint, body))
            .await
            .map_err(|_| {
                ClientError::Http(format!(
                    "no answer from {} within {}s",
                    self.socket_path,
                    limit.as_secs()
                ))
            })?
    }

    async fn send(
        &self,
        method: Method,
        endpoint: &str,
        body: Option<String>,
    ) -> Result<String, ClientError> {
        let uri: hyper::Uri = Uri::new(&self.socket_path, endpoint).into();
        let connector = UnixConnector;
        let client: Client<UnixConnector, Full<Bytes>> =
            Client::builder(TokioExecutor::new()).build(connector);

        let req = match body {
            Some(b) => Request::builder()
                .method(method)
                .uri(uri)
                .header("Content-Type", "application/json")
                .body(Full::new(Bytes::from(b)))
                .map_err(|e| ClientError::Http(e.to_string()))?,
            None => Request::builder()
                .method(method)
                .uri(uri)
                .body(Full::new(Bytes::new()))
                .map_err(|e| ClientError::Http(e.to_string()))?,
        };

        let response = client
            .request(req)
            .await
            .map_err(|e| ClientError::Http(e.to_string()))?;

        let status = response.status();
        let body_bytes = response
            .into_body()
            .collect()
            .await
            .map_err(|e| ClientError::Http(e.to_string()))?
            .to_bytes();

        let body_str = String::from_utf8_lossy(&body_bytes).to_string();

        if status.is_success() || status == StatusCode::NO_CONTENT {
            Ok(body_str)
        } else {
            Err(ClientError::Api {
                status,
                body: body_str,
            })
        }
    }

    /// Create a VM with the given configuration.
    pub async fn create_vm(&self, config: &VmConfig) -> Result<(), ClientError> {
        let body = serde_json::to_string(config).map_err(|e| ClientError::Json(e.to_string()))?;
        self.request(Method::PUT, "/api/v1/vm.create", Some(body))
            .await?;
        Ok(())
    }

    /// Boot a previously created VM.
    pub async fn boot_vm(&self) -> Result<(), ClientError> {
        self.request(Method::PUT, "/api/v1/vm.boot", None).await?;
        Ok(())
    }

    /// Shut down a running VM.
    pub async fn shutdown_vm(&self) -> Result<(), ClientError> {
        self.request(Method::PUT, "/api/v1/vm.shutdown", None)
            .await?;
        Ok(())
    }

    /// Delete a VM instance.
    pub async fn delete_vm(&self) -> Result<(), ClientError> {
        self.request(Method::PUT, "/api/v1/vm.delete", None).await?;
        Ok(())
    }

    /// Get VM info and state.
    pub async fn info(&self) -> Result<VmInfo, ClientError> {
        let body = self.request(Method::GET, "/api/v1/vm.info", None).await?;
        serde_json::from_str(&body).map_err(|e| ClientError::Json(e.to_string()))
    }

    /// Ping the VMM to check if it's alive.
    #[allow(dead_code)] // Health-probe helper for the VMM; kept for diagnostics.
    pub async fn ping(&self) -> Result<(), ClientError> {
        self.request(Method::PUT, "/api/v1/vmm.ping", None).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_socket_that_never_answers_times_out() {
        let dir = std::env::temp_dir().join(format!("ring-ch-client-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mute.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        // Accept and hold the connection without ever answering.
        let _held = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });

        let client = CloudHypervisorClient::new(path.to_str().unwrap());
        let result = client.info().await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            matches!(result, Err(ClientError::Http(ref m)) if m.contains("no answer")),
            "{result:?}"
        );
    }
}
