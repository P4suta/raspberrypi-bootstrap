use super::App;
use crate::network::{boolean, resets, span};
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};

const HELPER: &str = "/usr/local/bin/raspberrypi-maintenance";
const FLUSH: &str = "/usr/bin/journalctl --flush";
const RELINQUISH: &str = "/usr/bin/journalctl --relinquish-var";
/// The agreed bound on logs and measurements lost to a sudden power loss.
const MAX_LOSS: u64 = 6 * 3_600 * 1_000_000;

/// Checks the journal and app state units against the checkpoint contract.
pub(crate) fn check(root: &Path) -> Result<()> {
    let read = |path: &str| fs::read_to_string(root.join(path)).with_context(|| path.to_owned());
    journal(
        &read("config/journal/journal-in-memory.service")?,
        &read("config/journal/journal-checkpoint.service")?,
        &read("config/journal/journal-checkpoint.timer")?,
        &read("config/journal/runtime-size.conf")?,
    )
    .context("journal units")?;
    state(
        &read("apps/state/app-state@.service")?,
        &read("apps/state/app-state-checkpoint@.service")?,
        &read("apps/state/app-state-checkpoint@.timer")?,
        &read("apps/state/app-state-alert@.service")?,
    )
    .context("app state units")?;
    for (app, path) in [
        (App::Beszel, "apps/monitoring/beszel.container"),
        (App::Humidity, "apps/humidity/humidity-monitor.container"),
    ] {
        container(app, &read(path)?).context(path)?;
    }
    println!("Journal and app state units keep their checkpoint contract");
    Ok(())
}

/// The assignments of a unit file, where an empty assignment clears earlier values of its key.
struct Unit<'a>(Vec<(&'a str, &'a str, &'a str)>);

impl<'a> Unit<'a> {
    fn parse(text: &'a str) -> Result<Self> {
        Ok(Self(crate::assignments(text)?))
    }

    /// The effective list, where an empty assignment clears the values that systemd resets.
    fn values(&self, section: &str, key: &str) -> Vec<&'a str> {
        let mut values = Vec::new();
        for &(entry_section, entry_key, value) in &self.0 {
            if entry_section != section {
                continue;
            }
            if value.is_empty() {
                if resets(section, key, entry_key) {
                    values.clear();
                }
            } else if entry_key == key {
                values.push(value);
            }
        }
        values
    }

    /// The last assignment systemd accepts as a boolean, because it ignores the others.
    fn flag(&self, section: &str, key: &str) -> Option<bool> {
        self.0
            .iter()
            .rev()
            .filter(|&&(entry_section, entry_key, _)| entry_section == section && entry_key == key)
            .find_map(|&(_, _, value)| boolean(value))
    }

    fn value(&self, section: &str, key: &str) -> Option<&'a str> {
        self.values(section, key).last().copied()
    }

    fn names(&self, section: &str, key: &str) -> Vec<&'a str> {
        self.values(section, key)
            .into_iter()
            .flat_map(str::split_whitespace)
            .collect()
    }

    fn requires_name(&self, section: &str, key: &str, name: &str) -> Result<()> {
        ensure!(
            self.names(section, key).contains(&name),
            "{key}={name} is required"
        );
        Ok(())
    }

    fn commands(&self, key: &str, expected: &[&str]) -> Result<()> {
        ensure!(
            self.values("Service", key) == expected,
            "{key} must run exactly {expected:?}"
        );
        Ok(())
    }

    fn oneshot(&self, remains: bool) -> Result<()> {
        ensure!(
            self.value("Service", "Type") == Some("oneshot"),
            "the service must be a oneshot run"
        );
        let remain = self.flag("Service", "RemainAfterExit").unwrap_or(false);
        ensure!(remain == remains, "RemainAfterExit must be {remains}");
        Ok(())
    }

    /// Requires each timer setting and keeps it within the agreed loss window.
    fn period(&self, keys: &[&str]) -> Result<()> {
        for key in keys {
            let value = self
                .value("Timer", key)
                .with_context(|| format!("{key} is required"))?;
            ensure!(
                span(value)?.is_some_and(|period| period > 0 && period <= MAX_LOSS),
                "{key} must not exceed six hours, the accepted loss window"
            );
        }
        Ok(())
    }
}

fn journal(service: &str, checkpoint: &str, timer: &str, size: &str) -> Result<()> {
    let service = Unit::parse(service)?;
    service.oneshot(true)?;
    service.commands("ExecStart", &[RELINQUISH])?;
    service
        .commands("ExecStop", &[FLUSH])
        .context("a graceful shutdown must flush the journal to the SD card")?;
    service.requires_name("Unit", "After", "systemd-journal-flush.service")?;
    service.requires_name("Install", "WantedBy", "multi-user.target")?;
    let checkpoint = Unit::parse(checkpoint)?;
    checkpoint.oneshot(false)?;
    checkpoint.commands("ExecStart", &[FLUSH, RELINQUISH])?;
    checkpoint.requires_name("Unit", "Requisite", "journal-in-memory.service")?;
    let timer = Unit::parse(timer)?;
    timer.period(&["OnBootSec", "OnUnitActiveSec"])?;
    timer.requires_name("Install", "WantedBy", "timers.target")?;
    ensure!(
        Unit::parse(size)?
            .value("Journal", "RuntimeMaxUse")
            .is_some(),
        "RuntimeMaxUse must size the runtime journal for a checkpoint period"
    );
    Ok(())
}

fn state(service: &str, checkpoint: &str, timer: &str, alert: &str) -> Result<()> {
    let state = "app-state@%i.service";
    let report = "app-state-alert@%i.service";
    let service = Unit::parse(service)?;
    service.oneshot(true)?;
    service.commands("ExecStart", &[&format!("{HELPER} state-restore %i")])?;
    service
        .commands("ExecStop", &[&format!("{HELPER} state-unload %i")])
        .context("stopping the state unit must save the state")?;
    service.requires_name("Unit", "Wants", "app-state-checkpoint@%i.timer")?;
    service.requires_name("Unit", "OnFailure", report)?;
    ensure!(
        service
            .value("Service", "TimeoutStartSec")
            .map(span)
            .transpose()?
            .flatten()
            .is_some_and(|limit| limit > 0),
        "TimeoutStartSec must bound a restore"
    );
    let checkpoint = Unit::parse(checkpoint)?;
    checkpoint.oneshot(false)?;
    checkpoint.commands(
        "ExecStart",
        &[
            "/usr/bin/systemctl --user stop %i.service",
            &format!("{HELPER} state-save %i"),
        ],
    )?;
    checkpoint
        .commands(
            "ExecStopPost",
            &["/usr/bin/systemctl --user start --job-mode=fail %i.service"],
        )
        .context("the app must start again even when the save fails")?;
    checkpoint.requires_name("Unit", "Requisite", state)?;
    checkpoint.requires_name("Unit", "After", state)?;
    checkpoint.requires_name("Unit", "OnFailure", report)?;
    let timer = Unit::parse(timer)?;
    timer.period(&["OnActiveSec", "OnUnitActiveSec"])?;
    timer.requires_name("Unit", "PartOf", state)?;
    let alert = Unit::parse(alert)?;
    alert.commands("ExecStart", &[&format!("{HELPER} state-alert %i")])?;
    // A restore can fail at boot, before ntfy starts.
    alert.requires_name("Unit", "Wants", "monitoring-ntfy.service")?;
    alert.requires_name("Unit", "After", "monitoring-ntfy.service")
}

fn container(app: App, document: &str) -> Result<()> {
    let name = app.name();
    let unit = Unit::parse(document)?;
    let state = format!("app-state@{name}.service");
    unit.requires_name("Unit", "Requires", &state)?;
    unit.requires_name("Unit", "After", &state)?;
    ensure!(
        unit.values("Container", "ContainerName") == [name],
        "ContainerName must be {name}, the instance of its state unit"
    );
    let sources: Vec<_> = unit
        .values("Container", "Volume")
        .into_iter()
        .filter_map(|volume| {
            let mut fields = volume.split(':');
            let source = fields.next()?;
            (fields.next()? == app.data()).then_some(source)
        })
        .collect();
    let memory = format!("%t/state/{name}");
    ensure!(
        sources == [memory.as_str()],
        "mount {} only from {memory}",
        app.data()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{App, container, journal, state};
    use anyhow::Result;

    const IN_MEMORY: &str = include_str!("../../../config/journal/journal-in-memory.service");
    const CHECKPOINT: &str = include_str!("../../../config/journal/journal-checkpoint.service");
    const TIMER: &str = include_str!("../../../config/journal/journal-checkpoint.timer");
    const SIZE: &str = include_str!("../../../config/journal/runtime-size.conf");
    const STATE: &str = include_str!("../../../apps/state/app-state@.service");
    const SAVE: &str = include_str!("../../../apps/state/app-state-checkpoint@.service");
    const PERIOD: &str = include_str!("../../../apps/state/app-state-checkpoint@.timer");
    const ALERT: &str = include_str!("../../../apps/state/app-state-alert@.service");
    const BESZEL: &str = include_str!("../../../apps/monitoring/beszel.container");
    const HUMIDITY: &str = include_str!("../../../apps/humidity/humidity-monitor.container");

    /// Replaces text that the fixture must contain, so a stale fixture fails loudly.
    fn swap(text: &str, from: &str, to: &str) -> String {
        assert!(text.contains(from), "fixture lacks {from:?}");
        text.replacen(from, to, 1)
    }

    #[test]
    fn the_repository_units_keep_the_checkpoint_contract() -> Result<()> {
        journal(IN_MEMORY, CHECKPOINT, TIMER, SIZE)?;
        state(STATE, SAVE, PERIOD, ALERT)?;
        container(App::Beszel, BESZEL)?;
        container(App::Humidity, HUMIDITY)
    }

    #[test]
    fn rejects_journal_units_that_stop_flushing_or_stay_on_the_card() {
        for service in [
            swap(IN_MEMORY, "ExecStop=/usr/bin/journalctl --flush\n", ""),
            swap(
                IN_MEMORY,
                "ExecStop=/usr/bin/journalctl --flush",
                "ExecStop=-/usr/bin/journalctl --flush",
            ),
            swap(
                IN_MEMORY,
                "ExecStop=/usr/bin/journalctl --flush\n",
                "ExecStop=/usr/bin/journalctl --flush\nExecStop=\n",
            ),
            swap(
                IN_MEMORY,
                "ExecStart=/usr/bin/journalctl --relinquish-var\n",
                "",
            ),
            swap(IN_MEMORY, "--relinquish-var", "--smart-relinquish-var"),
            swap(IN_MEMORY, "RemainAfterExit=yes", "RemainAfterExit=no"),
            swap(IN_MEMORY, "After=systemd-journal-flush.service\n", ""),
            swap(IN_MEMORY, "WantedBy=multi-user.target", "WantedBy="),
        ] {
            assert!(
                journal(&service, CHECKPOINT, TIMER, SIZE).is_err(),
                "accepted:\n{service}"
            );
        }
        for checkpoint in [
            swap(
                CHECKPOINT,
                "ExecStart=/usr/bin/journalctl --relinquish-var\n",
                "",
            ),
            swap(CHECKPOINT, "ExecStart=/usr/bin/journalctl --flush\n", ""),
            swap(
                CHECKPOINT,
                "ExecStart=/usr/bin/journalctl --flush\nExecStart=/usr/bin/journalctl --relinquish-var",
                "ExecStart=/usr/bin/journalctl --relinquish-var\nExecStart=/usr/bin/journalctl --flush",
            ),
            swap(CHECKPOINT, "Requisite=journal-in-memory.service\n", ""),
        ] {
            assert!(
                journal(IN_MEMORY, &checkpoint, TIMER, SIZE).is_err(),
                "accepted:\n{checkpoint}"
            );
        }
    }

    #[test]
    fn rejects_a_journal_checkpoint_period_beyond_six_hours_or_a_missing_size_limit() {
        for timer in [
            swap(
                TIMER,
                "OnUnitActiveSec=6h\n",
                "OnUnitActiveSec=6h\nOnCalendar=\n",
            ),
            swap(TIMER, "OnUnitActiveSec=6h", "OnUnitActiveSec=7h"),
            swap(TIMER, "OnUnitActiveSec=6h\n", ""),
            swap(TIMER, "OnBootSec=6h", "OnBootSec=1d"),
            swap(
                TIMER,
                "WantedBy=timers.target",
                "WantedBy=multi-user.target",
            ),
        ] {
            assert!(
                journal(IN_MEMORY, CHECKPOINT, &timer, SIZE).is_err(),
                "accepted:\n{timer}"
            );
        }
        for size in ["", "[Journal]\n", "[Journal]\nRuntimeMaxUse=\n"] {
            assert!(
                journal(IN_MEMORY, CHECKPOINT, TIMER, size).is_err(),
                "accepted {size:?}"
            );
        }
    }

    #[test]
    fn rejects_state_units_that_lose_a_save_or_leave_the_app_stopped() {
        for service in [
            swap(
                STATE,
                "ExecStop=/usr/local/bin/raspberrypi-maintenance state-unload %i\n",
                "",
            ),
            swap(STATE, "state-unload %i", "state-save %i"),
            swap(STATE, "state-restore %i", "state-init %i"),
            swap(STATE, "RemainAfterExit=yes", "RemainAfterExit=no"),
            swap(STATE, "OnFailure=app-state-alert@%i.service\n", ""),
            swap(STATE, "Wants=app-state-checkpoint@%i.timer\n", ""),
            swap(STATE, "TimeoutStartSec=5min\n", ""),
        ] {
            assert!(
                state(&service, SAVE, PERIOD, ALERT).is_err(),
                "accepted:\n{service}"
            );
        }
        for checkpoint in [
            swap(
                SAVE,
                "ExecStopPost=/usr/bin/systemctl --user start --job-mode=fail %i.service\n",
                "",
            ),
            // A replacing start would cancel an explicit stop of the state unit.
            swap(SAVE, " --job-mode=fail", ""),
            swap(SAVE, "ExecStopPost=", "ExecStart="),
            swap(
                SAVE,
                "Type=oneshot\n",
                "Type=oneshot\nRemainAfterExit=yes\nRemainAfterExit=\n",
            ),
            swap(
                SAVE,
                "ExecStart=/usr/bin/systemctl --user stop %i.service\n",
                "",
            ),
            swap(
                SAVE,
                "ExecStart=/usr/local/bin/raspberrypi-maintenance state-save %i\n",
                "",
            ),
            swap(SAVE, "OnFailure=app-state-alert@%i.service\n", ""),
            swap(SAVE, "Requisite=app-state@%i.service\n", ""),
        ] {
            assert!(
                state(STATE, &checkpoint, PERIOD, ALERT).is_err(),
                "accepted:\n{checkpoint}"
            );
        }
        for timer in [
            swap(
                PERIOD,
                "OnUnitActiveSec=6h\n",
                "OnUnitActiveSec=6h\nOnCalendar=\n",
            ),
            swap(PERIOD, "OnUnitActiveSec=6h", "OnUnitActiveSec=12h"),
            swap(PERIOD, "OnActiveSec=6h\n", ""),
            swap(PERIOD, "PartOf=app-state@%i.service\n", ""),
        ] {
            assert!(
                state(STATE, SAVE, &timer, ALERT).is_err(),
                "accepted:\n{timer}"
            );
        }
        for alert in [
            swap(ALERT, "state-alert %i", "state-save %i"),
            swap(ALERT, "After=monitoring-ntfy.service\n", ""),
            swap(ALERT, "Wants=monitoring-ntfy.service\n", ""),
        ] {
            assert!(
                state(STATE, SAVE, PERIOD, &alert).is_err(),
                "accepted:\n{alert}"
            );
        }
    }

    #[test]
    fn rejects_containers_that_keep_state_on_the_card_or_start_without_their_state() {
        for (app, document, legacy) in [
            (App::Beszel, BESZEL, "beszel.volume:/beszel_data:U"),
            (App::Humidity, HUMIDITY, "%h/humidity-monitor:/data"),
        ] {
            let name = app.name();
            for altered in [
                swap(
                    document,
                    &format!("Requires=app-state@{name}.service\n"),
                    "",
                ),
                swap(
                    document,
                    &format!("Requires=app-state@{name}.service"),
                    &format!("Wants=app-state@{name}.service"),
                ),
                swap(document, &format!("After=app-state@{name}.service\n"), ""),
                swap(
                    document,
                    &format!("%t/state/{name}:"),
                    &format!("{legacy}#"),
                ),
                swap(document, &format!("%t/state/{name}:"), "%t/state/other:"),
                swap(
                    document,
                    &format!("ContainerName={name}"),
                    "ContainerName=other",
                ),
                format!("{document}[Container]\nVolume={legacy}\n"),
            ] {
                assert!(container(app, &altered).is_err(), "accepted:\n{altered}");
            }
        }
        assert!(container(App::Humidity, BESZEL).is_err());
    }
}
