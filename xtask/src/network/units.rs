use anyhow::{Context, Result, bail, ensure};
use std::{fs, ops::RangeInclusive, path::Path};

const SERVICE: &str = "wired-network-recovery.service";
const TIMER: &str = "wired-network-recovery.timer";
const HELPER: &str = "/usr/local/bin/raspberrypi-maintenance network-recover";
const SECTIONS: [&str; 4] = ["Unit", "Service", "Timer", "Install"];
const MICROSECONDS: u64 = 1_000_000;
/// A run never outlasts the minimum spacing between recovery rounds.
const MAX_RUN: u64 = super::BASE_SPACING.0 * MICROSECONDS;
const MAX_PERIOD: u64 = 60 * MICROSECONDS;
const MAX_FIRST_CHECK: u64 = 300 * MICROSECONDS;
const DEFAULT_ACCURACY: &str = "1min";
const DEFAULT_SYSLOG_LEVEL: &str = "info";
const JOURNAL_LEVEL: &str = "notice";
/// The `[Unit]` settings that systemd v257 parses with `config_parse_unit_deps`.
const DEPENDENCIES: [&str; 19] = [
    "Requires",
    "Requisite",
    "Wants",
    "BindsTo",
    "BindTo",
    "Upholds",
    "Conflicts",
    "Before",
    "After",
    "OnSuccess",
    "OnFailure",
    "PropagatesReloadTo",
    "PropagateReloadTo",
    "ReloadPropagatedFrom",
    "PropagateReloadFrom",
    "PropagatesStopTo",
    "StopPropagatedFrom",
    "PartOf",
    "JoinsNamespaceOf",
];
/// The `[Timer]` settings that systemd v257 parses with `config_parse_timer` into one list.
const TIMERS: [&str; 6] = [
    "OnCalendar",
    "OnActiveSec",
    "OnBootSec",
    "OnStartupSec",
    "OnUnitActiveSec",
    "OnUnitInactiveSec",
];

/// Checks the recovery units under `config/network` against the recovery contract.
pub(crate) fn check(root: &Path) -> Result<()> {
    let directory = root.join("config/network");
    service(&fs::read_to_string(directory.join(SERVICE))?).context(SERVICE)?;
    timer(&fs::read_to_string(directory.join(TIMER))?).context(TIMER)?;
    println!("Wired network recovery units keep their recovery contract");
    Ok(())
}

/// The assignments of a unit file in order, by section.
struct Unit<'a>(Vec<(&'a str, &'a str, &'a str)>);

impl<'a> Unit<'a> {
    fn parse(text: &'a str) -> Result<Self> {
        let mut section = None;
        let mut entries = Vec::new();
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with(['#', ';']) {
                continue;
            }
            ensure!(
                !line.ends_with('\\'),
                "continued unit lines need native review"
            );
            if line.starts_with('[') {
                let name = line
                    .strip_prefix('[')
                    .and_then(|line| line.strip_suffix(']'))
                    .context("invalid unit section header")?;
                ensure!(SECTIONS.contains(&name), "unexpected unit section [{name}]");
                section = Some(name);
                continue;
            }
            let (key, value) = line.split_once('=').context("invalid unit assignment")?;
            entries.push((
                section.context("unit assignment precedes its section")?,
                key.trim(),
                value.trim(),
            ));
        }
        Ok(Self(entries))
    }

    /// Every assignment to a key in order, including empty ones.
    fn assignments(&self, section: &str, key: &str) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |&&(entry_section, entry_key, _)| {
                entry_section == section && entry_key == key
            })
            .map(|&(_, _, value)| value)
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

    fn value(&self, section: &str, key: &str) -> Option<&'a str> {
        self.values(section, key).last().copied()
    }

    fn names(&self, section: &str, key: &str) -> Vec<&'a str> {
        self.values(section, key)
            .into_iter()
            .flat_map(str::split_whitespace)
            .collect()
    }
}

/// Whether an empty assignment to `assigned` clears the values of `key`.
/// systemd v257 `config_parse_unit_deps` ignores an empty dependency, and `config_parse_timer` frees every timer.
pub(crate) fn resets(section: &str, key: &str, assigned: &str) -> bool {
    match section {
        "Unit" if DEPENDENCIES.contains(&key) => false,
        "Timer" if TIMERS.contains(&key) => TIMERS.contains(&assigned),
        _ => assigned == key,
    }
}

/// systemd's `parse_boolean`, or `None` for a value that `config_parse_bool` ignores.
pub(crate) fn boolean(value: &str) -> Option<bool> {
    let spelled = |words: [&str; 6]| words.iter().any(|word| word.eq_ignore_ascii_case(value));
    if spelled(["1", "yes", "y", "true", "t", "on"]) {
        Some(true)
    } else if spelled(["0", "no", "n", "false", "f", "off"]) {
        Some(false)
    } else {
        None
    }
}

fn severity(level: &str) -> Result<u8> {
    Ok(match level {
        "emerg" => 0,
        "alert" => 1,
        "crit" => 2,
        "err" => 3,
        "warning" => 4,
        "notice" => 5,
        "info" => 6,
        "debug" => 7,
        _ => bail!("unknown syslog level {level}"),
    })
}

fn waits_for_network(name: &str) -> bool {
    name == "network-online.target" || name.starts_with("systemd-networkd-wait-online")
}

fn service(text: &str) -> Result<()> {
    let unit = Unit::parse(text)?;
    ensure!(
        unit.value("Service", "Type") == Some("oneshot"),
        "the recovery service must be a oneshot run"
    );
    ensure!(
        unit.assignments("Service", "RemainAfterExit")
            .filter_map(boolean)
            .last()
            != Some(true),
        "RemainAfterExit keeps the service active, so the timer never fires again"
    );
    ensure!(
        unit.values("Service", "ExecStart") == [HELPER],
        "the recovery service must run only `{HELPER}`"
    );
    ensure!(
        unit.values("Service", "TimeoutSec").is_empty(),
        "set the run limit with TimeoutStartSec"
    );
    bounded(unit.value("Service", "TimeoutStartSec"), 1..=MAX_RUN).context(
        "TimeoutStartSec must end a stuck run within ten minutes so the timer keeps firing",
    )?;
    ensure!(
        unit.value("Service", "LogLevelMax") == Some(JOURNAL_LEVEL),
        "LogLevelMax={JOURNAL_LEVEL} keeps routine runs out of the journal and keeps recovery entries"
    );
    ensure!(
        severity(
            unit.value("Service", "SyslogLevel")
                .unwrap_or(DEFAULT_SYSLOG_LEVEL)
        )? <= severity(JOURNAL_LEVEL)?,
        "SyslogLevel must keep unprefixed errors above LogLevelMax"
    );
    ensure!(
        matches!(
            unit.value("Service", "StandardOutput"),
            None | Some("journal" | "journal+console")
        ) && matches!(
            unit.value("Service", "StandardError"),
            None | Some("inherit" | "journal" | "journal+console")
        ),
        "recovery output must reach the journal"
    );
    for key in [
        "Wants",
        "Requires",
        "Requisite",
        "BindsTo",
        "PartOf",
        "Upholds",
        "After",
    ] {
        if let Some(name) = unit
            .names("Unit", key)
            .into_iter()
            .find(|name| waits_for_network(name))
        {
            bail!("{key}={name} waits for the link that the service repairs");
        }
    }
    for key in ["Requires", "Requisite", "BindsTo", "PartOf"] {
        ensure!(
            !unit
                .names("Unit", key)
                .contains(&"systemd-networkd.service"),
            "{key}=systemd-networkd.service would stop the run that restarts networkd"
        );
    }
    Ok(())
}

fn timer(text: &str) -> Result<()> {
    let unit = Unit::parse(text)?;
    let period = bounded(unit.value("Timer", "OnUnitInactiveSec"), 1..=MAX_PERIOD)
        .context("OnUnitInactiveSec must repeat the check within a minute of each run")?;
    bounded(unit.value("Timer", "OnBootSec"), 0..=MAX_FIRST_CHECK)
        .context("OnBootSec must start the first check within five minutes of boot")?;
    ensure!(
        span(
            unit.value("Timer", "AccuracySec")
                .unwrap_or(DEFAULT_ACCURACY)
        )?
        .is_some_and(|accuracy| accuracy <= period),
        "AccuracySec must not exceed the check period"
    );
    ensure!(
        unit.value("Timer", "Unit")
            .is_none_or(|name| name == SERVICE),
        "the timer must start {SERVICE}"
    );
    ensure!(
        unit.names("Install", "WantedBy").contains(&"timers.target"),
        "WantedBy=timers.target must start the timer at boot"
    );
    Ok(())
}

fn bounded(value: Option<&str>, limits: RangeInclusive<u64>) -> Result<u64> {
    span(value.context("the setting is missing")?)?
        .filter(|span| limits.contains(span))
        .context("the setting is unbounded or outside its limit")
}

/// A systemd time span in microseconds, or `None` for `infinity`.
pub(crate) fn span(value: &str) -> Result<Option<u64>> {
    if value == "infinity" {
        return Ok(None);
    }
    ensure!(!value.trim().is_empty(), "empty time span");
    let mut total = 0_u64;
    let mut rest = value.trim();
    while !rest.is_empty() {
        let digits = rest
            .find(|character: char| !character.is_ascii_digit())
            .unwrap_or(rest.len());
        ensure!(
            digits > 0,
            "time span `{value}` needs a whole number before each unit"
        );
        let number: u64 = rest[..digits].parse()?;
        rest = &rest[digits..];
        let letters = rest
            .find(|character: char| !character.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        let scale = match &rest[..letters] {
            "us" | "usec" => 1,
            "ms" | "msec" => 1_000,
            "" | "s" | "sec" | "second" | "seconds" => MICROSECONDS,
            "m" | "min" | "minute" | "minutes" => 60 * MICROSECONDS,
            "h" | "hr" | "hour" | "hours" => 3_600 * MICROSECONDS,
            "d" | "day" | "days" => 86_400 * MICROSECONDS,
            "w" | "week" | "weeks" => 604_800 * MICROSECONDS,
            unit => bail!("unsupported time unit `{unit}`"),
        };
        total = number
            .checked_mul(scale)
            .and_then(|part| total.checked_add(part))
            .context("time span overflows")?;
        rest = rest[letters..].trim_start();
    }
    Ok(Some(total))
}

#[cfg(test)]
mod tests {
    use super::{service, span, timer};
    use anyhow::Result;

    const SERVICE: &str = include_str!("../../../config/network/wired-network-recovery.service");
    const TIMER: &str = include_str!("../../../config/network/wired-network-recovery.timer");

    fn add(text: &str, section: &str, line: &str) -> String {
        text.replacen(
            &format!("[{section}]\n"),
            &format!("[{section}]\n{line}\n"),
            1,
        )
    }

    fn append(text: &str, line: &str) -> String {
        format!("{text}{line}\n")
    }

    /// Replaces text that the fixture must contain, so a stale fixture fails loudly.
    fn swap(text: &str, from: &str, to: &str) -> String {
        assert!(text.contains(from), "fixture lacks {from:?}");
        text.replacen(from, to, 1)
    }

    #[test]
    fn the_repository_units_keep_the_recovery_contract() -> Result<()> {
        service(SERVICE)?;
        timer(TIMER)
    }

    #[test]
    fn rejects_a_service_that_runs_something_else_or_never_ends() {
        for altered in [
            SERVICE.replace("Type=oneshot", "Type=simple"),
            SERVICE.replace("network-recover", "host-check"),
            SERVICE.replace("ExecStart=/usr/local/bin", "ExecStart=-/usr/local/bin"),
            append(SERVICE, "ExecStart=/usr/bin/true"),
            append(SERVICE, "ExecStart="),
            SERVICE.replace("TimeoutStartSec=5min\n", ""),
            SERVICE.replace("TimeoutStartSec=5min", "TimeoutStartSec=infinity"),
            SERVICE.replace("TimeoutStartSec=5min", "TimeoutStartSec=11min"),
            SERVICE.replace("TimeoutStartSec=5min", "TimeoutStartSec=0"),
            append(SERVICE, "TimeoutStartSec="),
            append(SERVICE, "TimeoutSec=infinity"),
        ] {
            assert!(service(&altered).is_err(), "accepted:\n{altered}");
        }
    }

    #[test]
    fn rejects_a_service_that_hides_recovery_or_logs_routine_runs() {
        for altered in [
            SERVICE.replace("LogLevelMax=notice\n", ""),
            SERVICE.replace("LogLevelMax=notice", "LogLevelMax=info"),
            SERVICE.replace("LogLevelMax=notice", "LogLevelMax=warning"),
            SERVICE.replace("SyslogLevel=err\n", ""),
            SERVICE.replace("SyslogLevel=err", "SyslogLevel=info"),
            append(SERVICE, "StandardOutput=null"),
            append(SERVICE, "StandardError=file:/tmp/recovery.log"),
        ] {
            assert!(service(&altered).is_err(), "accepted:\n{altered}");
        }
    }

    #[test]
    fn rejects_a_service_that_waits_for_or_stops_with_the_network_it_repairs() {
        for line in [
            "Wants=network-online.target",
            "After=network.target network-online.target",
            "Requires=systemd-networkd-wait-online.service",
            "After=systemd-networkd-wait-online@eth0.service",
            "Requires=systemd-networkd.service",
            "BindsTo=systemd-networkd.service",
            "PartOf=systemd-networkd.service",
            "Requisite=systemd-networkd.service",
        ] {
            let altered = add(SERVICE, "Unit", line);
            assert!(service(&altered).is_err(), "accepted {line}");
        }
    }

    #[test]
    fn an_empty_dependency_assignment_keeps_earlier_dependencies() {
        for lines in [
            "PartOf=systemd-networkd.service\nPartOf=",
            "Wants=network-online.target\nWants=",
        ] {
            let altered = add(SERVICE, "Unit", lines);
            assert!(service(&altered).is_err(), "accepted {lines:?}");
        }
    }

    #[test]
    fn an_empty_exec_start_still_resets_the_command_list() -> Result<()> {
        service(&swap(
            SERVICE,
            "ExecStart=",
            "ExecStart=/usr/bin/true\nExecStart=\nExecStart=",
        ))
    }

    #[test]
    fn rejects_a_service_that_stays_active_after_its_run() {
        for value in ["yes", "true", "on", "1", "y", "t", "YES", "On"] {
            let altered = append(SERVICE, &format!("RemainAfterExit={value}"));
            assert!(
                service(&altered).is_err(),
                "accepted RemainAfterExit={value}"
            );
        }
        for lines in [
            "RemainAfterExit=yes\nRemainAfterExit=",
            "RemainAfterExit=yes\nRemainAfterExit=maybe",
        ] {
            let altered = append(SERVICE, lines);
            assert!(service(&altered).is_err(), "accepted {lines:?}");
        }
    }

    #[test]
    fn accepts_a_service_that_ends_inactive() -> Result<()> {
        for lines in [
            "RemainAfterExit=no",
            "RemainAfterExit=OFF",
            "RemainAfterExit=yes\nRemainAfterExit=false",
        ] {
            service(&append(SERVICE, lines))?;
        }
        Ok(())
    }

    #[test]
    fn rejects_unit_syntax_the_check_cannot_read() {
        for altered in [
            SERVICE.replace("Type=oneshot", "Type=\\\noneshot"),
            format!("Type=oneshot\n{SERVICE}"),
            SERVICE.replace("[Service]", "[Service"),
        ] {
            assert!(service(&altered).is_err(), "accepted:\n{altered}");
        }
    }

    #[test]
    fn rejects_a_timer_that_stops_polling_promptly() {
        for altered in [
            TIMER.replace("OnUnitInactiveSec=30s", "OnUnitInactiveSec=5min"),
            TIMER.replace("OnUnitInactiveSec=30s\n", ""),
            TIMER.replace("OnUnitInactiveSec=30s", "OnUnitInactiveSec=infinity"),
            TIMER.replace("OnBootSec=1min\n", ""),
            TIMER.replace("OnBootSec=1min", "OnBootSec=1h"),
            TIMER.replace("AccuracySec=1s\n", ""),
            TIMER.replace("AccuracySec=1s", "AccuracySec=1min"),
            add(TIMER, "Timer", "Unit=other.service"),
            TIMER.replace("WantedBy=timers.target", "WantedBy=multi-user.target"),
            TIMER.replace("[Install]\nWantedBy=timers.target\n", ""),
        ] {
            assert!(timer(&altered).is_err(), "accepted:\n{altered}");
        }
        assert!(timer(&add(TIMER, "Timer", "Unit=wired-network-recovery.service")).is_ok());
    }

    #[test]
    fn an_empty_timer_assignment_resets_every_earlier_timer() {
        for to in [
            "OnUnitInactiveSec=30s\nOnBootSec=\nOnBootSec=1min\n",
            "OnUnitInactiveSec=30s\nOnCalendar=\nOnBootSec=1min\n",
        ] {
            let altered = swap(TIMER, "OnBootSec=1min\nOnUnitInactiveSec=30s\n", to);
            assert!(timer(&altered).is_err(), "accepted:\n{altered}");
        }
    }

    #[test]
    fn other_timer_settings_keep_their_own_empty_assignments() -> Result<()> {
        timer(&add(
            &swap(TIMER, "AccuracySec=1s\n", ""),
            "Timer",
            "AccuracySec=1s\nUnit=\nOnActiveSec=",
        ))
    }

    #[test]
    fn reads_systemd_time_spans() -> Result<()> {
        for (value, expected) in [
            ("30s", Some(30_000_000)),
            ("30", Some(30_000_000)),
            ("1min 30s", Some(90_000_000)),
            ("1min30s", Some(90_000_000)),
            ("2h", Some(7_200_000_000)),
            ("500ms", Some(500_000)),
            ("infinity", None),
        ] {
            assert_eq!(span(value)?, expected, "{value}");
        }
        for invalid in ["", "1.5min", "1M", "min", "5 parsecs", "-1s"] {
            assert!(span(invalid).is_err(), "accepted {invalid}");
        }
        Ok(())
    }
}
