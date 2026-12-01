pub mod configs;
pub mod deployments;
pub mod events;
pub mod users;

use sqlx::SqlitePool;

pub async fn load_all_fixtures(pool: &SqlitePool) {
    users::load(pool).await;
    deployments::load(pool).await;
    configs::load(pool).await;
    events::load(pool).await;
}

/// Writes an executable script for a test to run.
///
/// The file is written by a child process, never through a descriptor of the
/// test process: tests run in parallel threads, and a `fork` by another test
/// between this write and its `exec` would inherit a writable descriptor on
/// the script, making the kernel refuse to run it (`ETXTBSY`, "Text file
/// busy") at random.
pub fn write_executable(path: &std::path::Path, content: &str) {
    use std::io::Write as _;
    let mut writer = std::process::Command::new("sh")
        .arg("-c")
        .arg("cat > \"$1\" && chmod 755 \"$1\"")
        .arg("sh")
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("spawn sh to write a test script");
    writer
        .stdin
        .take()
        .expect("the writer's stdin")
        .write_all(content.as_bytes())
        .expect("send the test script");
    assert!(
        writer.wait().expect("wait for the writer").success(),
        "could not write {}",
        path.display()
    );
}
