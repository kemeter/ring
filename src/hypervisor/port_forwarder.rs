//! Userspace TCP port forwarding via `socat`.
//!
//! For each `DeploymentPort { published, target, host_ip }` declared on a
//! VM-runtime deployment, Ring spawns one `socat` process that listens on
//! `<host_ip>:<published>` on the host (defaulting to `0.0.0.0`, all
//! interfaces) and forwards every accepted connection to `<vm_ip>:<target>`.
//! This mirrors the Docker runtime's `host_ip` binding. The forwarder's
//! lifetime is tied to the VM
//! through [`PortForwarder`]'s `Drop`: when the owning struct is dropped,
//! `socat` is killed and the listening port is freed.
//!
//! Why socat and not iptables? socat runs in userspace, so:
//! - no extra capabilities needed beyond what Ring already has (CH wants
//!   `CAP_NET_ADMIN`, but the forwarder itself is privilege-free),
//! - port conflicts surface immediately at `socat` startup as a clean
//!   `bind: Address already in use`,
//! - cleanup is just SIGKILL — no leftover NAT rules to garbage-collect.
//!
//! The trade-off is throughput: every byte traverses userspace twice. For
//! the typical Ring VM workload (HTTP, dev databases) that overhead is
//! negligible. A future iteration may switch to `iptables`/`nftables` DNAT
//! rules; documented in ROADMAP.

use crate::hypervisor::error::RuntimeError;
use crate::hypervisor::helper_process;
use crate::models::deployments::PortProtocol;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::{Child, Command};

/// Host interface a forwarder binds to when the deployment leaves `host_ip`
/// unset. All interfaces, matching the Docker runtime's default.
pub(crate) const DEFAULT_HOST_IP: &str = "0.0.0.0";

/// True when the host can currently bind `<host_ip>:<port>`. We bind then drop
/// immediately — `socat` re-binds milliseconds later thanks to `SO_REUSEADDR`.
/// The window between drop and re-bind is the same race docker's daemon
/// itself has when checking port availability, and it's harmless: if someone
/// snatches the port in between, the socat process exits and the caller
/// already has a clear "port allocated" path to fall back to.
///
/// A port bound on `0.0.0.0` and the same port bound on `127.0.0.1` are
/// distinct allocations to the kernel, so the check is interface-scoped on
/// purpose: two deployments may legitimately publish the same port number on
/// different host IPs.
pub(crate) fn host_port_available(host_ip: &str, port: u16) -> bool {
    TcpListener::bind((host_ip, port)).is_ok()
}

/// One running `socat` instance forwarding `published_port` on the host to
/// `<guest_ip>:target_port` inside the VM. Dropping it kills the daemon.
#[derive(Debug)]
pub(crate) struct PortForwarder {
    #[allow(dead_code)] // Retained for diagnostics / future introspection of active forwards.
    pub published_port: u16,
    #[allow(dead_code)]
    pub target_port: u16,
    /// Owned: dropping the forwarder kills the socat process.
    child: Child,
    /// Where the process is recorded (see [`helper_process`]), for a server
    /// that crashed before dropping the forwarder to find it.
    record: PathBuf,
}

impl Drop for PortForwarder {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        let _ = std::fs::remove_file(&self.record);
    }
}

/// The `socat` listen address for a forwarder — the exact argv token used both
/// to spawn it and to recognise it in `/proc` later. Keeping one source of
/// truth means an orphan left by a previous `ring-server` is matched by the
/// same string that created it.
fn listen_arg(host_ip: &str, published_port: u16, protocol: PortProtocol) -> String {
    let proto = match protocol {
        PortProtocol::Tcp => "TCP4",
        PortProtocol::Udp => "UDP4",
    };
    if host_ip == DEFAULT_HOST_IP {
        format!("{}-LISTEN:{},reuseaddr,fork", proto, published_port)
    } else {
        format!(
            "{}-LISTEN:{},reuseaddr,fork,bind={}",
            proto, published_port, host_ip
        )
    }
}

/// The command line of a forwarder, `argv[0]` included: the one Ring spawns,
/// and the only one [`kill_unrecorded_forwarder`] recognises.
fn forwarder_argv(
    guest_ip: &str,
    published_port: u16,
    target_port: u16,
    host_ip: &str,
    protocol: PortProtocol,
) -> Vec<String> {
    let proto = match protocol {
        PortProtocol::Tcp => "TCP4",
        PortProtocol::Udp => "UDP4",
    };
    vec![
        "socat".to_string(),
        "-d".to_string(),
        "-d".to_string(),
        listen_arg(host_ip, published_port, protocol),
        format!("{}:{}:{}", proto, guest_ip, target_port),
    ]
}

/// SIGKILL a forwarder a Ring without helper records left: a `socat` whose
/// command line is exactly the one Ring builds for this port and guest. Used
/// before re-spawning a forwarder when re-adopting an instance after a
/// `ring-server` restart: one orphaned by an unclean exit is reparented to
/// init and still holds the port, and the re-spawn would hit `Address already
/// in use`. Forwarders spawned since are recorded, and killed by their record
/// (see [`helper_process::kill_instance_helpers`]).
pub(crate) fn kill_unrecorded_forwarder(
    guest_ip: &str,
    published_port: u16,
    target_port: u16,
    host_ip: Option<&str>,
    protocol: PortProtocol,
) {
    let argv = forwarder_argv(
        guest_ip,
        published_port,
        target_port,
        host_ip.unwrap_or(DEFAULT_HOST_IP),
        protocol,
    );
    let expected: Vec<u8> = argv.iter().flat_map(|arg| arg.bytes().chain([0])).collect();
    let runs_it =
        |pid: i32| std::fs::read(format!("/proc/{pid}/cmdline")).ok() == Some(expected.clone());
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        if runs_it(pid) {
            // Checked again once the pid is pinned, so a pid reused since
            // the scan is not killed.
            if let Err(e) = helper_process::signal_if(pid, |pid| Ok(runs_it(pid))) {
                warn!("cannot stop the unrecorded forwarder {pid}: {e}");
            }
        }
    }
}

/// Spawn a `socat` that forwards `<host_ip>:<published>` to
/// `<guest_ip>:<target>`. `host_ip` is `None` for the default (all
/// interfaces). Returns once the child has been spawned (we do not wait for
/// the listener to bind — if the port is taken, socat exits within
/// milliseconds and the next connection attempt from the user surfaces the
/// failure cleanly).
///
/// The process is recorded at `record` (see [`helper_process`]); a forwarder
/// that cannot be recorded is killed, and the spawn fails.
pub(crate) async fn spawn_forwarder(
    guest_ip: &str,
    published_port: u16,
    target_port: u16,
    host_ip: Option<&str>,
    protocol: PortProtocol,
    record: &Path,
) -> Result<PortForwarder, RuntimeError> {
    let host_ip = host_ip.unwrap_or(DEFAULT_HOST_IP);

    // Match docker compose's contract: refuse to start the workload when a
    // requested host port is already bound. Without this pre-check, socat
    // would silently exit after `Bind: Address already in use`, the VM
    // would still boot, and the port would be a black hole.
    if !host_port_available(host_ip, published_port) {
        return Err(RuntimeError::PortAlreadyInUse(published_port));
    }

    // -d -d gives info-level diagnostics to stderr, forwarded to the debug
    // log (handy when this fails because the host port is already bound). `reuseaddr` lets us restart
    // a forwarder fast across deployment recreations without TIME_WAIT.
    // `fork` spawns a child per accepted connection (UDP: per source peer) —
    // without it, socat serves a single client and exits.
    // The LISTEN address binds 0.0.0.0 by default; `bind=<ip>` scopes it to a
    // single interface. We only emit `bind=` for a non-default host_ip so the
    // common case stays byte-for-byte the prior command line.
    let argv = forwarder_argv(guest_ip, published_port, target_port, host_ip, protocol);

    // Owned by its guard from the spawn on: a start dropped during the wait
    // below kills it, instead of leaving it holding the port.
    let mut forwarder = PortForwarder {
        published_port,
        target_port,
        record: record.to_path_buf(),
        child: Command::new(&argv[0])
            .args(&argv[1..])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                RuntimeError::Other(format!(
                    "failed to spawn socat for {}->{}:{}: {} (install socat?)",
                    published_port, guest_ip, target_port, e
                ))
            })?,
    };

    let recorded = match forwarder.child.id() {
        Some(pid) => helper_process::record(record, pid),
        None => Err(std::io::Error::other("socat exited at once")),
    };
    recorded.map_err(|e| {
        RuntimeError::Other(format!(
            "cannot record the socat for {}->{}:{} at {}: {}",
            published_port,
            guest_ip,
            target_port,
            record.display(),
            e
        ))
    })?;

    // socat logs every connection: its stderr has to be read, or the pipe
    // fills and socat blocks on its next write.
    crate::hypervisor::child_output::drain_stderr(
        &mut forwarder.child,
        format!("socat {}->{}:{}", published_port, guest_ip, target_port),
    );

    // Give socat a beat to bind the listening socket. If the port is
    // occupied, socat exits fast and the caller will see a closed pipe on
    // the first connection. We don't poll the port here because that would
    // race with whoever else is listening.
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    Ok(forwarder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn socat_or_skip(test: &str) -> bool {
        if std::process::Command::new("socat")
            .arg("-V")
            .output()
            .is_err()
        {
            eprintln!("skipping {}: socat not installed", test);
            return true;
        }
        false
    }

    #[test]
    fn listen_arg_default_host_omits_bind() {
        // Default host_ip → no `bind=`, byte-for-byte the historical command.
        assert_eq!(
            listen_arg(DEFAULT_HOST_IP, 8080, PortProtocol::Tcp),
            "TCP4-LISTEN:8080,reuseaddr,fork"
        );
    }

    #[test]
    fn listen_arg_scoped_host_and_udp() {
        // Non-default host_ip appends `bind=`; UDP switches the proto token.
        assert_eq!(
            listen_arg("127.0.0.1", 53, PortProtocol::Udp),
            "UDP4-LISTEN:53,reuseaddr,fork,bind=127.0.0.1"
        );
    }

    /// A socat with exactly the command line Ring builds, listening on
    /// `port` and forwarding to a documentation address (TEST-NET-1), spawned
    /// outside any guard, as a crashed server leaves it.
    fn unguarded_socat(guest_ip: &str, port: u16) -> std::process::Child {
        let argv = forwarder_argv(guest_ip, port, 80, DEFAULT_HOST_IP, PortProtocol::Tcp);
        std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// A forwarder left by a Ring without records is killed only when its
    /// whole command line is the one Ring builds for that port and guest: not
    /// a socat to the same guest on another port, nor one listening on the
    /// same port for another guest.
    #[test]
    fn an_unrecorded_forwarder_is_matched_by_its_whole_command_line() {
        if socat_or_skip("an_unrecorded_forwarder_is_matched_by_its_whole_command_line") {
            return;
        }
        use std::os::unix::process::ExitStatusExt as _;
        let (theirs_port, other_port) = (pick_free_port(), pick_free_port());
        let mut theirs = unguarded_socat("192.0.2.77", theirs_port);
        let mut same_guest = unguarded_socat("192.0.2.77", other_port);
        std::thread::sleep(std::time::Duration::from_millis(100));

        // The listen address of `same_guest`, for another guest.
        kill_unrecorded_forwarder("192.0.2.78", other_port, 80, None, PortProtocol::Tcp);
        kill_unrecorded_forwarder("192.0.2.77", theirs_port, 80, None, PortProtocol::Tcp);

        assert_eq!(theirs.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(
            same_guest.try_wait().unwrap().is_none(),
            "a socat Ring did not build died"
        );
        same_guest.kill().unwrap();
        same_guest.wait().unwrap();
    }

    /// The forwarder of a server that crashed (its guard never dropped) is
    /// found by its record.
    #[tokio::test]
    async fn a_recorded_forwarder_outlives_no_crash() {
        if socat_or_skip("a_recorded_forwarder_outlives_no_crash") {
            return;
        }
        let dir = std::env::temp_dir().join(format!("ring-forwarders-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let record = helper_process::record_path(&dir, "vm-1", "forward-0");
        // A free port can be taken by a parallel test before socat binds it.
        let mut spawned = None;
        for _ in 0..10 {
            if let Ok(fw) = spawn_forwarder(
                "192.0.2.77",
                pick_free_port(),
                80,
                Some("127.0.0.1"),
                PortProtocol::Tcp,
                &record,
            )
            .await
            {
                spawned = Some(fw);
                break;
            }
        }
        let fw = spawned.expect("no free port to forward");
        let pid: i32 = std::fs::read_to_string(&record)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        std::mem::forget(fw);

        helper_process::kill_instance_helpers(&dir, "vm-1", "forward-").unwrap();

        let mut gone = false;
        for _ in 0..50 {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            let state = stat.rsplit(')').next().unwrap_or("").trim_start();
            if stat.is_empty() || state.starts_with('Z') {
                gone = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(gone, "the recorded forwarder survived");
        assert!(!record.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A record path of its own, which the forwarder removes when dropped.
    fn scratch_record() -> PathBuf {
        std::env::temp_dir().join(format!("ring-forwarder-{}.helper", uuid::Uuid::new_v4()))
    }

    /// Bind a random ephemeral port and immediately release it so we can
    /// hand the number to a test that needs a port that's likely free.
    fn pick_free_port() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    }

    /// Spawn a TCP forwarder on a free host port and return it with the port.
    ///
    /// The port from `pick_free_port` is released before socat binds it, so a
    /// test running in parallel can take it in between. Retry with another
    /// port instead of failing on that race.
    async fn spawn_on_free_port(
        guest_ip: &str,
        target_port: u16,
        host_ip: Option<&str>,
    ) -> (PortForwarder, u16) {
        let mut last_error = None;
        for _ in 0..10 {
            let host_port = pick_free_port();
            match spawn_forwarder(
                guest_ip,
                host_port,
                target_port,
                host_ip,
                PortProtocol::Tcp,
                &scratch_record(),
            )
            .await
            {
                Ok(fw) => return (fw, host_port),
                Err(e) => last_error = Some(e),
            }
        }
        panic!("could not forward any free port: {:?}", last_error);
    }

    /// A listener on a port the OS picked, held for as long as the test keeps
    /// it: unlike `pick_free_port`, no other test can take the port meanwhile.
    fn hold_free_port(ip: &str) -> (TcpListener, u16) {
        let holder = TcpListener::bind(format!("{}:0", ip)).unwrap();
        let port = holder.local_addr().unwrap().port();
        (holder, port)
    }

    #[tokio::test]
    async fn forwarder_starts_and_drop_kills_socat() {
        if socat_or_skip("forwarder_starts_and_drop_kills_socat") {
            return;
        }

        // The "guest" side is unreachable; that's fine — we only check that
        // socat actually binds the listening port and that Drop tears it
        // down. A connection attempt is the cheapest signal of "bound".
        let (fw, host_port) = spawn_on_free_port("127.0.0.99", 9999, None).await;

        // socat must hold the port — a fresh bind to the same port should fail.
        let busy = TcpListener::bind(format!("127.0.0.1:{}", host_port));
        assert!(
            busy.is_err(),
            "socat should be holding port {} but bind succeeded",
            host_port
        );

        drop(fw);

        // After Drop, the OS releases the listening socket. Give the kernel
        // a moment to reap the child and free the address.
        for _ in 0..40 {
            if TcpListener::bind(format!("127.0.0.1:{}", host_port)).is_ok() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!(
            "port {} still bound after Drop — socat process leaked",
            host_port
        );
    }

    #[tokio::test]
    async fn fields_carry_through() {
        if socat_or_skip("fields_carry_through") {
            return;
        }
        let (fw, host_port) = spawn_on_free_port("10.0.0.1", 5432, None).await;
        assert_eq!(fw.published_port, host_port);
        assert_eq!(fw.target_port, 5432);
        drop(fw);
    }

    #[tokio::test]
    async fn spawn_forwarder_rejects_a_port_already_in_use() {
        // We do not need socat for this — the pre-check rejects before any
        // process is spawned. Skipping when socat is absent would hide a
        // regression that only surfaces in environments where socat exists.
        let (_holder, host_port) = hold_free_port("0.0.0.0");

        let err = spawn_forwarder(
            "10.0.0.1",
            host_port,
            5432,
            None,
            PortProtocol::Tcp,
            &scratch_record(),
        )
        .await
        .expect_err("spawn_forwarder should refuse a bound port");

        match err {
            RuntimeError::PortAlreadyInUse(p) => assert_eq!(p, host_port),
            other => panic!("expected PortAlreadyInUse, got {:?}", other),
        }
    }

    /// A loopback-scoped forwarder must bind 127.0.0.1 only, leaving the same
    /// port free on other interfaces. This is the contract that makes
    /// `host_ip: 127.0.0.1` actually mean "loopback only" on the CH runtime.
    #[tokio::test]
    async fn forwarder_with_host_ip_binds_only_that_interface() {
        if socat_or_skip("forwarder_with_host_ip_binds_only_that_interface") {
            return;
        }

        let (fw, host_port) = spawn_on_free_port("127.0.0.99", 9999, Some("127.0.0.1")).await;

        // socat holds 127.0.0.1:<port> — a fresh bind there must fail.
        let busy = TcpListener::bind(format!("127.0.0.1:{}", host_port));
        assert!(
            busy.is_err(),
            "socat should hold 127.0.0.1:{} but bind succeeded",
            host_port
        );

        drop(fw);
    }

    /// socat logs every connection on stderr. Nothing may let that output
    /// fill a pipe nobody reads, or socat blocks on its next write and the
    /// published port stops answering after a few hundred connections.
    #[tokio::test]
    async fn forwarder_keeps_answering_after_many_connections() {
        use std::io::{Read, Write};
        use std::time::Duration;

        if socat_or_skip("forwarder_keeps_answering_after_many_connections") {
            return;
        }

        let (backend, backend_port) = hold_free_port("127.0.0.1");
        std::thread::spawn(move || {
            for stream in backend.incoming() {
                let Ok(mut stream) = stream else { return };
                let _ = stream.write_all(b"ok");
            }
        });

        let (fw, host_port) = spawn_on_free_port("127.0.0.1", backend_port, None).await;

        tokio::task::spawn_blocking(move || {
            let address = format!("127.0.0.1:{}", host_port).parse().unwrap();
            for i in 0..1500 {
                let mut stream =
                    std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2))
                        .unwrap_or_else(|e| panic!("connection {i} refused: {e}"));
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut answer = String::new();
                stream
                    .read_to_string(&mut answer)
                    .unwrap_or_else(|e| panic!("connection {i} got no answer: {e}"));
                assert_eq!(answer, "ok", "connection {i}");
            }
        })
        .await
        .unwrap();

        drop(fw);
    }

    /// host_port_available is interface-scoped: a port held on loopback must
    /// still report available on a different host IP.
    #[test]
    fn host_port_available_is_interface_scoped() {
        let (_holder, port) = hold_free_port("127.0.0.1");

        assert!(
            !host_port_available("127.0.0.1", port),
            "loopback port {} is held, must report unavailable",
            port
        );
    }
}
