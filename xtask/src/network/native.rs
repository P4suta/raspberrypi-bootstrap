use super::{
    Action, BootId, Health, INTERFACE, Priority, Recovery, Unavailable, Uptime, carry_out, decide,
    description, resume, save,
};
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    fmt::Display,
    fs,
    io::{self, ErrorKind, Read},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const STATE: &str = "/run/raspberrypi-maintenance/network-recovery.json";
const NETWORKCTL: &str = "/usr/bin/networkctl";
const SYSTEMCTL: &str = "/usr/bin/systemctl";
const STATUS_LIMIT: Duration = Duration::from_secs(20);
const STATUS_POLL: Duration = Duration::from_millis(10);

fn journal(priority: Priority, message: impl Display) {
    println!("<{}>{message}", priority.level());
}

fn run(command: &mut Command) -> Result<Vec<u8>> {
    let output = command
        .output()
        .with_context(|| format!("start {command:?}"))?;
    ensure!(
        output.status.success(),
        "{command:?} failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

fn read_state() -> Result<Option<Vec<u8>>> {
    match fs::read(STATE) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("read network recovery state"),
    }
}

fn persist(state: &Recovery, boot: &BootId) -> Result<()> {
    match save(state, boot)? {
        Some(text) => crate::host::replace(Path::new(STATE), text.as_bytes(), 0o600),
        None => match fs::remove_file(STATE) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        },
    }
    .context("save network recovery state")
}

fn execute(action: Action) -> Result<()> {
    let mut command = match action {
        Action::Reconfigure => {
            let mut command = Command::new(NETWORKCTL);
            command.args(["reconfigure", INTERFACE]);
            command
        }
        Action::Restart => {
            let mut command = Command::new(SYSTEMCTL);
            command.args(["restart", "systemd-networkd.service"]);
            command
        }
    };
    run(&mut command).map(drop)
}

/// Runs a networkd status query and stops it once `limit` passes.
/// The outer error reports a child process that this helper couldn't wait for or stop.
fn query(command: &mut Command, limit: Duration) -> Result<Result<Vec<u8>, Unavailable>> {
    let deadline = Instant::now() + limit;
    let Ok(mut child) = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Ok(Err(Unavailable::Failed));
    };
    let mut stdout = child.stdout.take().context("capture status output")?;
    let reader = thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes)?;
        Ok(bytes)
    });
    // The standard library has no timed wait for a child process.
    loop {
        if let Some(status) = child
            .try_wait()
            .context("wait for networkctl status")?
            .filter(|_| reader.is_finished())
        {
            let output = reader
                .join()
                .map_err(|_| anyhow!("status output reader panicked"))?;
            return Ok(match output {
                Ok(bytes) if status.success() => Ok(bytes),
                _ => Err(Unavailable::Failed),
            });
        }
        if Instant::now() >= deadline {
            child.kill().context("stop networkctl status")?;
            child.wait().context("reap networkctl status")?;
            return Ok(Err(Unavailable::TimedOut));
        }
        thread::sleep(STATUS_POLL);
    }
}

/// Pairs the link's health with the time its status query returned.
/// A slow query therefore can't shorten the fault grace period.
fn observe(
    query: impl FnOnce() -> Result<Health>,
    clock: impl FnOnce() -> Result<Uptime>,
) -> Result<(Health, Uptime)> {
    let health = query()?;
    Ok((health, clock()?))
}

pub(crate) fn recover() -> Result<()> {
    let Some(_lock) = crate::host::try_lock()? else {
        journal(
            Priority::Notice,
            "network recovery deferred while another host maintenance operation is active",
        );
        return Ok(());
    };
    let boot = BootId::parse(&fs::read_to_string("/proc/sys/kernel/random/boot_id")?)?;
    let (state, discarded) = resume(read_state()?.as_deref(), &boot);
    if let Some(event) = discarded {
        journal(event.priority(), event);
        fs::remove_file(STATE).context("remove unreadable network recovery state")?;
    }
    let (health, now) = observe(
        || {
            Ok(description::health(query(
                Command::new(NETWORKCTL).args(["status", "--json=short", INTERFACE]),
                STATUS_LIMIT,
            )?))
        },
        || Uptime::parse(&fs::read_to_string("/proc/uptime")?),
    )?;
    carry_out(
        decide(&state, health, now),
        &state,
        |next| persist(next, &boot),
        journal,
        execute,
    )
}

#[cfg(test)]
mod tests {
    use super::{observe, query};
    use crate::network::{Health, Unavailable, Uptime};
    use anyhow::Result;
    use std::{
        cell::Cell,
        process::Command,
        time::{Duration, Instant},
    };

    #[test]
    fn the_clock_is_read_after_the_status_query_returns() -> Result<()> {
        let queried = Cell::new(false);
        let observed = observe(
            || {
                queried.set(true);
                Ok(Health::Healthy)
            },
            || Ok(Uptime(if queried.get() { 200 } else { 180 })),
        )?;
        assert_eq!(observed, (Health::Healthy, Uptime(200)));
        Ok(())
    }

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn a_status_query_returns_what_the_command_printed() -> Result<()> {
        assert_eq!(
            query(&mut shell("printf '{}'"), Duration::from_secs(5))?,
            Ok(b"{}".to_vec())
        );
        Ok(())
    }

    #[test]
    fn a_failing_or_missing_status_command_is_unavailable() -> Result<()> {
        assert_eq!(
            query(
                &mut shell("echo refused >&2; exit 3"),
                Duration::from_secs(5)
            )?,
            Err(Unavailable::Failed)
        );
        assert_eq!(
            query(
                &mut Command::new("/nonexistent/networkctl"),
                Duration::from_secs(5)
            )?,
            Err(Unavailable::Failed)
        );
        Ok(())
    }

    #[test]
    fn a_status_query_that_outlasts_its_limit_is_stopped() -> Result<()> {
        let started = Instant::now();
        assert_eq!(
            query(&mut shell("sleep 5"), Duration::from_millis(200))?,
            Err(Unavailable::TimedOut)
        );
        assert!(started.elapsed() < Duration::from_secs(4));
        Ok(())
    }
}
