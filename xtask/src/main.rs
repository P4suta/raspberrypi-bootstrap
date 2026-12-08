use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{env, fs, path::Path};

mod host;
mod network;
mod operations;
mod publication;
mod routing;
mod state;

pub(crate) struct OperationLock(fs::File);

impl OperationLock {
    pub(crate) fn acquire(file: fs::File) -> Result<Self> {
        Self::try_acquire(file)?.context("another operation holds the lock")
    }

    /// Waits until other holders release the lock.
    pub(crate) fn wait(file: fs::File) -> Result<Self> {
        file.lock()?;
        Ok(Self(file))
    }

    /// Returns `None` while another holder keeps the lock.
    pub(crate) fn try_acquire(file: fs::File) -> Result<Option<Self>> {
        match file.try_lock() {
            Ok(()) => Ok(Some(Self(file))),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }
}

impl Drop for OperationLock {
    fn drop(&mut self) {
        if let Err(error) = self.0.unlock() {
            eprintln!("Could not release operation lock: {error}");
        }
    }
}

const USAGE: &str = "raspberrypi-maintenance check | check-publication | check-dependencies | preflight | preflight-init MISE AGENT | humidity-prepare DIRECTORY ADDRESS | cached CONFIG ID | prepare|retire-nas|reader-password|reader-password-resume|reader-password-check|configure|status|notifications|verify CONFIG | host-plan|host-check CONFIG | host-apply CONFIG BACKUP | host-restore|agent-migrate|agent-restore BACKUP | host-recover | network-recover | portal-render CONFIG OUTPUT | memory-bootline PATH | source-stage SOURCE OUTPUT | source-verify SOURCE | apps-check | monitoring-check | apps-restart metrics|notifications|agent|telephone | state-init|state-restore|state-save|state-unload|state-alert monitoring-beszel|humidity-monitor";

/// Returns each `(section, key, value)` assignment of a unit in order.
fn assignments(document: &str) -> Result<Vec<(&str, &str, &str)>> {
    let mut section = "";
    let mut found = Vec::new();
    for line in document.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        ensure!(
            !line.ends_with('\\'),
            "continued unit values need native review"
        );
        if line.starts_with('[') && line.ends_with(']') {
            section = &line[1..line.len() - 1];
            continue;
        }
        let (name, value) = line.split_once('=').context("invalid unit assignment")?;
        found.push((section, name.trim(), value.trim()));
    }
    Ok(found)
}

fn values<'a>(document: &'a str, key: &str) -> Result<Vec<&'a str>> {
    Ok(assignments(document)?
        .into_iter()
        .filter(|&(section, name, _)| section == "Container" && name == key)
        .map(|(_, _, value)| value)
        .collect())
}

/// Each Podman health check run writes the libpod database on the SD card, so systemd supervises app containers instead.
fn validate_supervision(document: &str) -> Result<()> {
    let assignments = assignments(document)?;
    let mut health: Vec<_> = assignments
        .iter()
        .filter(|&&(section, name, _)| section == "Container" && name.starts_with("Health"))
        .map(|&(_, name, value)| (name, value))
        .collect();
    health.sort_unstable();
    ensure!(
        health == [("HealthCmd", "none"), ("HealthInterval", "disable")],
        "declare only HealthCmd=none and HealthInterval=disable, because each Podman health check writes its database to the SD card and HealthCmd=none alone still leaves a health timer"
    );
    for &(section, name, value) in &assignments {
        if section != "Container" {
            continue;
        }
        ensure!(
            !(name == "Notify" && value.eq_ignore_ascii_case("healthy")),
            "Notify=healthy waits for a Podman health check"
        );
        if name == "PodmanArgs" {
            ensure!(
                !value.contains(['"', '\'', '\\']),
                "quoted or escaped PodmanArgs need native review"
            );
            let arguments: Vec<_> = value.split_whitespace().collect();
            ensure!(
                !arguments
                    .iter()
                    .any(|argument| argument.starts_with("--health"))
                    && !arguments
                        .iter()
                        .any(|argument| argument.eq_ignore_ascii_case("--sdnotify=healthy"))
                    && !arguments.windows(2).any(|pair| {
                        pair[0] == "--sdnotify" && pair[1].eq_ignore_ascii_case("healthy")
                    }),
                "PodmanArgs must not configure a Podman health check"
            );
        }
    }
    let restart = assignments
        .iter()
        .filter(|&&(section, name, _)| section == "Service" && name == "Restart")
        .map(|&(_, _, value)| value)
        .next_back();
    ensure!(
        matches!(restart, Some("on-failure" | "always")),
        "systemd must restart the container after it fails"
    );
    Ok(())
}

fn validate_app_supervision(root: &Path) -> Result<usize> {
    let mut pending = vec![root.join("apps")];
    let mut checked = 0;
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "container")
            {
                validate_supervision(&fs::read_to_string(&path)?)
                    .with_context(|| path.display().to_string())?;
                checked += 1;
            }
        }
    }
    Ok(checked)
}

fn validate_container(document: &str) -> Result<()> {
    const SHA256_HEX_LENGTH: usize = 64;
    const PUBLISHED_PORT_FIELDS: usize = 3;
    const LOOPBACK_HOST: &str = "127.0.0.1";
    let images = values(document, "Image")?;
    ensure!(images.len() == 1, "one pinned image is required");
    let (_, digest) = images[0]
        .split_once("@sha256:")
        .context("image digest is required")?;
    ensure!(
        digest.len() == SHA256_HEX_LENGTH && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid image digest"
    );
    let ports = values(document, "PublishPort")?;
    ensure!(!ports.is_empty(), "a loopback listener is required");
    for port in ports {
        let parts: Vec<_> = port.split(':').collect();
        ensure!(
            parts.len() == PUBLISHED_PORT_FIELDS && parts[0] == LOOPBACK_HOST,
            "listener must bind only to loopback"
        );
        for part in &parts[1..] {
            ensure!(part.parse::<u16>()? > 0, "port zero is not allowed");
        }
    }
    ensure!(
        values(document, "PodmanArgs")?
            .iter()
            .all(|value| *value == "--security-opt=no-new-privileges"),
        "PodmanArgs may only reinforce the declared privilege boundary"
    );
    for (name, required) in [
        ("User", "10001:10001"),
        ("ReadOnly", "true"),
        ("DropCapability", "all"),
        ("NoNewPrivileges", "true"),
    ] {
        ensure!(
            values(document, name)? == [required],
            "invalid container boundary: {name}"
        );
    }
    Ok(())
}

fn validate_documents(hub: &str, ntfy: &str, server: &Value) -> Result<()> {
    const NTFY_AUTH_DATABASE: &str = "/var/lib/ntfy/auth.db";
    validate_container(hub).context("hub")?;
    validate_container(ntfy).context("ntfy")?;
    ensure!(
        server["auth-file"] == NTFY_AUTH_DATABASE,
        "persistent authentication backend is required"
    );
    ensure!(
        server["auth-default-access"] == "deny-all",
        "anonymous access must be denied"
    );
    ensure!(
        server["enable-signup"] == false,
        "public sign-up must be disabled"
    );
    ensure!(
        server["log-level-overrides"] == json!(["tag=manager -> warn"]),
        "log the ntfy manager tag at warning level, because each per-minute stats line rewrites journal pages on the SD card"
    );
    Ok(())
}

fn main() -> Result<()> {
    let arguments: Vec<_> = env::args().skip(1).collect();
    if let [command, app] = arguments.as_slice()
        && let Some(operation) = state::Operation::parse(command)
    {
        return state::run(operation, app);
    }
    match arguments.as_slice() {
        [command, directory, address] if command == "humidity-prepare" => {
            operations::humidity::register(Path::new(directory), address)
        }
        [command, site, networks, destination] if command == "routing-config" => {
            routing::write(site, networks, Path::new(destination))
        }
        [command] if command == "check" => check(Path::new(".")),
        [command] if command == "check-publication" => publication::check(Path::new(".")),
        [command] if command == "check-dependencies" => publication::dependencies(Path::new(".")),
        [command] if command == "preflight" => operations::local_preflight(),
        [command, config, output] if command == "portal-render" => {
            host::render_portal(Path::new(config), Path::new(output))
        }
        [command, config] if command == "host-plan" => host::plan(Path::new(config)),
        [command, config] if command == "host-check" => host::check(Path::new(config)),
        [command, config, backup] if command == "host-apply" => {
            host::apply(Path::new(config), Path::new(backup))
        }
        [command, backup] if command == "host-restore" => host::restore(Path::new(backup)),
        [command] if command == "host-recover" => host::recover(),
        [command] if command == "network-recover" => network::recover(),
        [command, path] if command == "memory-bootline" => host::bootline(Path::new(path)),
        [command, app] if command == "state-alert" => state::alert(app),
        [command, operation, app, runtime, home] if command == "state-files" => {
            state::files(operation, app, Path::new(runtime), Path::new(home))
        }
        [command, source, destination] if command == "source-stage" => {
            host::stage(Path::new(source), Path::new(destination))
        }
        [command, source] if command == "source-verify" => host::verify(Path::new(source)),
        [command, backup] if command == "agent-migrate" => host::agent_migrate(Path::new(backup)),
        [command, backup] if command == "agent-restore" => host::agent_restore(Path::new(backup)),
        [command] if command == "apps-check" => host::apps_check(),
        [command] if command == "monitoring-check" => host::monitoring_check(),
        [command, service] if command == "apps-restart" => host::apps_restart(service),
        [command] if command == "--help" || command == "-h" => {
            println!("{USAGE} | humidity-preflight IMAGE WORKSPACE");
            println!("raspberrypi-maintenance routing-config SITE NETWORKS DESTINATION");
            Ok(())
        }
        [command, mise, agent] if command == "preflight-init" => {
            operations::initialize_preflight(Path::new(mise), Path::new(agent))
        }
        [command, image, workspace] if command == "humidity-preflight" => {
            operations::preflight::humidity::local(Path::new(image), Path::new(workspace))
        }
        [command, config, id] if command == "cached" => operations::cached(Path::new(config), id),
        [command, config] if command == "prepare" => operations::prepare(Path::new(config)),
        [command, config] if command == "retire-nas" => operations::retire_nas(Path::new(config)),
        [command, config] if command == "reader-password" => {
            operations::reader_password(Path::new(config))
        }
        [command, config] if command == "reader-password-check" => {
            operations::reader_password_check(Path::new(config))
        }
        [command, config] if command == "reader-password-resume" => {
            operations::reader_password_resume(Path::new(config))
        }
        [command, config] if command == "configure" => operations::configure(Path::new(config)),
        [command, config] if command == "status" => operations::status(Path::new(config)),
        [command, config] if command == "verify" => operations::verify(Path::new(config)),
        [command, action] if command == "fixture" => operations::fixture(action),
        [command, config] if command == "notifications" => {
            operations::notifications(Path::new(config))
        }
        _ => bail!("usage: {USAGE}"),
    }
}

fn check(root: &Path) -> Result<()> {
    network::check(root)?;
    let memory = fs::read_to_string(root.join(
        "image/layer/tailscale-development.d/for/linux-base/cmdline.d/90-memory-accounting",
    ))?;
    ensure!(
        host::MemoryBootLine::parse(&memory)?.0 == memory,
        "image kernel policy must enable memory accounting"
    );
    validate_container(&fs::read_to_string(
        root.join("apps/quadlet/excalidraw.container"),
    )?)?;
    validate_app_supervision(root)?;
    state::check(root)?;
    let path = root.join("apps/monitoring");
    validate_documents(
        &fs::read_to_string(path.join("beszel.container"))?,
        &fs::read_to_string(path.join("ntfy.container"))?,
        &serde_json::from_slice(&fs::read(path.join("ntfy.json"))?)?,
    )?;
    println!(
        "Private listener, image identity, process permissions, and authentication checks passed"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        OperationLock, validate_app_supervision, validate_documents, validate_supervision,
    };
    use anyhow::{Context, Result};
    use serde_json::{Value, json};

    use std::fs;

    #[test]
    fn a_held_lock_defers_instead_of_failing() -> Result<()> {
        let path = std::env::temp_dir().join(format!("pi-operation-lock-{}", std::process::id()));
        let open = || {
            fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
        };
        let held = OperationLock::try_acquire(open()?)?.context("first holder")?;
        assert!(OperationLock::try_acquire(open()?)?.is_none());
        assert!(OperationLock::acquire(open()?).is_err());
        drop(held);
        assert!(OperationLock::try_acquire(open()?)?.is_some());
        fs::remove_file(path)?;
        Ok(())
    }

    fn container(image: &str, port: &str) -> String {
        format!(
            "[Container]\nImage={image}\nPublishPort={port}\nUser=10001:10001\nReadOnly=true\nDropCapability=all\nNoNewPrivileges=true\n"
        )
    }

    fn pinned() -> String {
        format!("example.invalid/service@sha256:{}", "a".repeat(64))
    }

    fn server() -> Value {
        json!({"auth-file":"/var/lib/ntfy/auth.db", "auth-default-access":"deny-all", "enable-signup":false, "log-level-overrides":["tag=manager -> warn"]})
    }

    #[test]
    fn refuses_ntfy_configurations_that_log_routine_server_stats() {
        for overrides in [
            Value::Null,
            json!([]),
            json!("tag=manager -> warn"),
            json!(["tag=manager -> info"]),
            json!(["tag=manager -> debug", "tag=manager -> warn"]),
            json!(["tag = manager -> debug", "tag=manager -> warn"]),
            json!(["tag=startup -> warn"]),
        ] {
            let mut config = server();
            config["log-level-overrides"] = overrides.clone();
            assert!(
                validate_documents(
                    &container(&pinned(), "127.0.0.1:8090:8090"),
                    &container(&pinned(), "127.0.0.1:8081:8080"),
                    &config,
                )
                .is_err(),
                "accepted {overrides}"
            );
        }
    }

    #[test]
    fn refuses_missing_or_volatile_authentication_backend() {
        for backend in [
            Value::Null,
            json!(""),
            json!(":memory:"),
            json!("/tmp/auth.db"),
        ] {
            let mut config = server();
            config["auth-file"] = backend;
            assert!(
                validate_documents(
                    &container(&pinned(), "127.0.0.1:8090:8090"),
                    &container(&pinned(), "127.0.0.1:8081:8080"),
                    &config,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn refuses_podman_argument_listener_bypasses() {
        for arguments in [
            "--publish=0.0.0.0:9090:8090",
            "--publish 0.0.0.0:9090:8090",
            "-p0.0.0.0:9090:8090",
            "-p 0.0.0.0:9090:8090",
            "\"--publish=0.0.0.0:9090:8090\"",
            "--publish-all",
            "-P",
            "--network=host",
        ] {
            let hub = format!(
                "{}PodmanArgs={arguments}\n",
                container(&pinned(), "127.0.0.1:8090:8090")
            );
            assert!(
                validate_documents(
                    &hub,
                    &container(&pinned(), "127.0.0.1:8081:8080"),
                    &server()
                )
                .is_err(),
                "accepted {arguments}"
            );
        }
    }

    #[test]
    fn accepts_private_pinned_services() -> Result<()> {
        validate_documents(
            &container(&pinned(), "127.0.0.1:8090:8090"),
            &container(&pinned(), "127.0.0.1:8081:8080"),
            &server(),
        )
    }

    #[test]
    fn refuses_anonymous_read_or_write() {
        for access in ["read-write", "read-only", "write-only"] {
            let mut config = server();
            config["auth-default-access"] = json!(access);
            assert!(
                validate_documents(
                    &container(&pinned(), "127.0.0.1:8090:8090"),
                    &container(&pinned(), "127.0.0.1:8081:8080"),
                    &config,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn refuses_unpinned_or_exposed_services() {
        for (image, port) in [
            (
                "example.invalid/service:latest".to_owned(),
                "127.0.0.1:8090:8090",
            ),
            (pinned(), "8090:8090"),
            (pinned(), "0.0.0.0:8090:8090"),
            (pinned(), "[::]:8090:8090"),
        ] {
            assert!(
                validate_documents(
                    &container(&image, port),
                    &container(&pinned(), "127.0.0.1:8081:8080"),
                    &server(),
                )
                .is_err()
            );
        }
    }

    #[test]
    fn refuses_a_second_exposed_listener() {
        let ntfy = format!(
            "{}PublishPort=0.0.0.0:80:8080\n",
            container(&pinned(), "127.0.0.1:8081:8080")
        );
        assert!(
            validate_documents(
                &container(&pinned(), "127.0.0.1:8090:8090"),
                &ntfy,
                &server(),
            )
            .is_err()
        );
    }

    fn supervised(health: &str) -> String {
        format!(
            "{}{health}[Service]\nRestart=on-failure\n",
            container(&pinned(), "127.0.0.1:8097:8080")
        )
    }

    const HEALTH_OFF: &str = "HealthCmd=none\nHealthInterval=disable\n";

    #[test]
    fn refuses_containers_that_keep_a_podman_health_check_or_timer() {
        for extra in [
            "HealthInterval=5m\n",
            "HealthCmd=/bin/true\n",
            "HealthInterval=disable\n",
            "HealthOnFailure=kill\n",
            "HealthStartupCmd=/bin/true\n",
            "Notify=healthy\n",
            "Notify=Healthy\n",
            "PodmanArgs=--health-cmd=/bin/true\n",
            "PodmanArgs=--cpus=1 --health-interval 30s\n",
            "PodmanArgs=--sdnotify=healthy\n",
            "PodmanArgs=--sdnotify healthy\n",
            "PodmanArgs=\"--health-cmd=/bin/true\"\n",
            "PodmanArgs=--hea\"\"lth-cmd=/bin/true\n",
            "PodmanArgs='--health-cmd=/bin/true'\n",
            "PodmanArgs=--hea\\lth-cmd=/bin/true\n",
        ] {
            let health = format!("{HEALTH_OFF}{extra}");
            assert!(
                validate_supervision(&supervised(&health)).is_err(),
                "accepted {health:?}"
            );
        }
        for health in [
            "",
            "HealthCmd=none\n",
            "HealthInterval=disable\n",
            "HealthCmd=/bin/true\nHealthInterval=disable\n",
            "HealthCmd=none\nHealthInterval=30s\n",
        ] {
            assert!(
                validate_supervision(&supervised(health)).is_err(),
                "accepted {health:?}"
            );
        }
    }

    #[test]
    fn refuses_containers_that_systemd_does_not_restart() {
        let unrestarted = format!(
            "{}{HEALTH_OFF}",
            container(&pinned(), "127.0.0.1:8097:8080")
        );
        assert!(validate_supervision(&unrestarted).is_err());
        assert!(validate_supervision(&format!("{unrestarted}[Service]\nRestart=no\n")).is_err());
    }

    #[test]
    fn accepts_containers_without_health_checks_that_restart_on_failure() -> Result<()> {
        validate_supervision(&supervised(HEALTH_OFF))?;
        validate_supervision(&supervised("HealthInterval=disable\nHealthCmd=none\n"))?;
        validate_supervision(&supervised(&format!("{HEALTH_OFF}Notify=true\n")))?;
        validate_supervision(&supervised(&format!(
            "{HEALTH_OFF}PodmanArgs=--cpus=1 --memory=2g\n"
        )))
    }

    #[test]
    fn every_app_container_disables_podman_health_checks() -> Result<()> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let checked = validate_app_supervision(&root)?;
        assert!(checked >= 5, "checked only {checked} app containers");
        Ok(())
    }

    #[test]
    fn refuses_missing_authentication_policy() {
        assert!(
            validate_documents(
                &container(&pinned(), "127.0.0.1:8090:8090"),
                &container(&pinned(), "127.0.0.1:8081:8080"),
                &json!({}),
            )
            .is_err()
        );
    }
}
