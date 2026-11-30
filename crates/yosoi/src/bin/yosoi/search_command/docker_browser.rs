//! Run the CLI and its owned Brave browser together on a virtual display.

#[cfg(target_os = "linux")]
use std::path::Path;
use std::{env, fs, process::ExitCode};

use anyhow::{Context as _, Result};
use tokio::process::Command;
use yosoi::{Policy, browser::BrowserEngine};

use super::SearchArgs;

const RUNTIME_POLICY: &str = "/run/yosoi-search-policy.json";

pub(super) fn in_container() -> bool {
    env::var_os("YOSOI_SEARCH_IN_CONTAINER").is_some_and(|value| value == "1")
}

pub(super) fn policy() -> Result<(Policy, Option<String>)> {
    let mut policy: Policy = serde_json::from_reader(fs::File::open(RUNTIME_POLICY)?)?;
    if policy.browser.executable.is_none() && policy.browser.engine == BrowserEngine::Chrome {
        policy.browser.executable = Some("/opt/google/chrome/chrome".into());
    }
    policy.validate()?;
    Ok((policy, env::var("YOSOI_SEARCH_PROFILE").ok()))
}

#[cfg(target_os = "linux")]
pub(super) async fn run(
    args: &SearchArgs,
    policy: &Policy,
    profile: Option<&str>,
) -> Result<ExitCode> {
    use rustix::process::{getegid, geteuid};
    use sha2::{Digest as _, Sha256};
    use std::{
        net::{Ipv4Addr, TcpListener},
        path::PathBuf,
        process::Stdio,
    };
    use yosoi::{registry::Registry, search};

    use crate::surface_command::interruption;

    const DEFAULT_IMAGE: &str = "yosoi-brave-verification:local";
    const SECCOMP_SHA256: &str = "7df54f14f794a8870d8182a3653085ffc716d30a2fec9e722776c3f8c862f063";
    const GUEST_JOURNAL: &str = "/tmp/yosoi-search-registry.jsonl";

    let uid = geteuid();
    anyhow::ensure!(
        !uid.is_root(),
        "Brave verification in Docker requires a non-root user"
    );
    let user = format!("{}:{}", uid.as_raw(), getegid().as_raw());
    let image = env::var("YOSOI_SEARCH_DOCKER_IMAGE").unwrap_or_else(|_| DEFAULT_IMAGE.into());
    let query = args.query.as_deref().context("Search query is required")?;
    search::new(query).context("invalid Search query")?;
    let directory = tempfile::tempdir()?;
    let seccomp = directory.path().join("seccomp.json");
    let sandbox_profile = Command::new("docker")
        .args([
            "run",
            "--pull=never",
            "--rm",
            "--network=none",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges:true",
            "--entrypoint=cat",
            "--",
        ])
        .args([&image, "/usr/share/yosoi/search-seccomp.json"])
        .output()
        .await
        .context("could not run Docker")?;
    anyhow::ensure!(
        sandbox_profile.status.success(),
        "could not load the Brave verification image {image}\n{}\nBuild the image with docker build -f docker/chromium/search.Dockerfile -t {DEFAULT_IMAGE} .",
        String::from_utf8_lossy(&sandbox_profile.stderr).trim()
    );
    anyhow::ensure!(
        format!("{:x}", Sha256::digest(&sandbox_profile.stdout)) == SECCOMP_SHA256,
        "the Docker image does not contain the expected Chromium sandbox profile"
    );
    fs::write(&seccomp, sandbox_profile.stdout)?;
    let authored_policy = directory.path().join("policy.json");
    fs::write(&authored_policy, policy.to_canonical_json()?)?;
    let executable = env::current_exe()?;

    // Bind the exact journal and lock, with their original permissions. The
    // child runs under the caller's UID and still shares registry locking.
    let registry = match args.registry.open()? {
        Some(registry) => registry,
        None => match policy
            .respectfulness
            .as_ref()
            .and_then(|traffic| traffic.registry_path.as_ref())
        {
            Some(path) => Registry::jsonl(path)?,
            None => Registry::new()?,
        },
    };
    let mut lock = registry.path().as_os_str().to_owned();
    lock.push(".lock");
    let lock = PathBuf::from(lock);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let published = format!("127.0.0.1:{port}:6080");
    let mut command = Command::new("docker");
    command
        .args([
            "create",
            "--pull=never",
            "--rm",
            "--init",
            "--interactive",
            "--tty",
        ])
        .args([
            "--user",
            &user,
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges:true",
        ])
        .arg(format!("--security-opt=seccomp={}", seccomp.display()))
        .args([
            "--cpus=1",
            "--memory=2g",
            "--pids-limit=512",
            "--shm-size=1g",
        ])
        .args(["--publish", &published])
        .args([
            "--env",
            "YOSOI_SEARCH_IN_CONTAINER=1",
            "--env",
            "BROWSER_COUNT=1",
            "--env",
            "VIEWER_MODE=local",
        ])
        .arg("--env")
        .arg(format!("YOSOI_VIEWER_PUBLISHED_PORT={port}"))
        .arg("--mount")
        .arg(bind_mount(&executable, "/run/yosoi-search/yosoi", true)?)
        .arg("--mount")
        .arg(bind_mount(&authored_policy, RUNTIME_POLICY, true)?)
        .arg("--mount")
        .arg(bind_mount(registry.path(), GUEST_JOURNAL, false)?)
        .arg("--mount")
        .arg(bind_mount(
            &lock,
            "/tmp/yosoi-search-registry.jsonl.lock",
            false,
        )?);
    if let Some(profile) = profile {
        command
            .arg("--env")
            .arg(format!("YOSOI_SEARCH_PROFILE={profile}"));
    }
    command.args(["--", &image]).args([
        "search",
        "-p",
        "brave",
        "-i",
        "--verify-in-browser",
        "--registry",
        GUEST_JOURNAL,
    ]);
    if args.reporting.enabled {
        command.arg("--stats");
    }
    command.args(["--", query]);
    let created = command.output().await.context("could not run Docker")?;
    anyhow::ensure!(
        created.status.success(),
        "could not create the Brave verification container using {image}\n{}\nBuild the image with docker build -f docker/chromium/search.Dockerfile -t {DEFAULT_IMAGE} .",
        String::from_utf8_lossy(&created.stderr).trim()
    );
    let container = String::from_utf8(created.stdout)?;
    let container = container.trim();
    anyhow::ensure!(
        container.len() == 64 && container.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Docker did not return a container ID"
    );

    // Docker claims the selected loopback port on start. If another process
    // claims it first, startup fails instead of exposing a different listener.
    drop(listener);
    let result = async {
        let mut child = Command::new("docker")
            .args(["start", "--attach", "--interactive", container])
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .context("could not attach the terminal to the Brave verification container")?;
        tokio::select! {
            status = child.wait() => {
                let status = status?;
                Ok(ExitCode::from(status.code().and_then(|code| u8::try_from(code).ok()).unwrap_or(1)))
            }
            interrupted = interruption() => {
                interrupted?;
                Ok(ExitCode::from(130))
            }
        }
    }
    .await;
    // Also clean up containers left created by an attach or port-binding error.
    let _ = Command::new("docker")
        .args(["rm", "--force", container])
        .output()
        .await;
    result
}

#[cfg(target_os = "linux")]
fn bind_mount(source: &Path, target: &str, read_only: bool) -> Result<String> {
    let source = source
        .to_str()
        .context("Docker bind-mount path must be UTF-8")?;
    let access = if read_only { ",readonly" } else { "" };
    // Docker parses --mount as CSV. Quote the source field, including any
    // embedded comma or quote, so paths cannot add mount options.
    Ok(format!(
        "type=bind,\"source={}\",target={target}{access}",
        source.replace('"', "\"\""),
    ))
}

#[cfg(not(target_os = "linux"))]
pub(super) async fn run(
    _args: &SearchArgs,
    _policy: &Policy,
    _profile: Option<&str>,
) -> Result<ExitCode> {
    anyhow::bail!("Brave verification in Docker currently requires Linux")
}

pub(super) async fn open_viewer() -> Result<String> {
    let result = Command::new("/usr/local/bin/viewerctl")
        .args(["open", "--browser", "1"])
        .output()
        .await
        .context("could not start the Brave viewer")?;
    anyhow::ensure!(
        result.status.success(),
        "could not open the Brave viewer: {}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    String::from_utf8(result.stdout)?
        .lines()
        .find_map(|line| line.strip_prefix("viewer URL: "))
        .filter(|link| link.starts_with("http://127.0.0.1:"))
        .map(str::to_owned)
        .context("viewer did not provide a localhost URL")
}

pub(super) async fn close_viewer() -> Result<()> {
    let result = Command::new("/usr/local/bin/viewerctl")
        .arg("close")
        .output()
        .await
        .context("could not close the Brave viewer")?;
    anyhow::ensure!(result.status.success(), "could not close the Brave viewer");
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
#[test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assertion checks Docker CSV escaping"
)]
fn search_docker_mount_keeps_commas_and_quotes_inside_the_source_field() -> Result<()> {
    let mount = bind_mount(Path::new(r#"/tmp/search, "quoted""#), "/run/search", true)?;
    assert_eq!(
        mount,
        r#"type=bind,"source=/tmp/search, ""quoted""",target=/run/search,readonly"#
    );
    Ok(())
}
