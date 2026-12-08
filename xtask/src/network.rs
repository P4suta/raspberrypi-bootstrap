use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt;

mod description;
mod native;
mod units;

pub(crate) use native::recover;
pub(crate) use units::{boolean, check, resets, span};

pub(crate) const INTERFACE: &str = "eth0";
const FAULT_GRACE: Seconds = Seconds(180);
const ESCALATION_DELAY: Seconds = Seconds(120);
const BASE_SPACING: Seconds = Seconds(600);
const MAX_SPACING: Seconds = Seconds(3600);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Seconds(u64);

impl Seconds {
    fn minutes(self) -> u64 {
        self.0 / 60
    }
}

/// Seconds since boot, read from the first field of `/proc/uptime`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Uptime(u64);

impl Uptime {
    pub(crate) fn parse(proc_uptime: &str) -> Result<Self> {
        let seconds = proc_uptime
            .split_whitespace()
            .next()
            .and_then(|field| field.split('.').next())
            .context("uptime is missing")?;
        Ok(Self(seconds.parse().context("invalid uptime")?))
    }

    fn after(self, delay: Seconds) -> Self {
        Self(self.0.saturating_add(delay.0))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct BootId(String);

impl BootId {
    pub(crate) fn parse(text: &str) -> Result<Self> {
        const UUID_LENGTH: usize = 36;
        const HYPHENS: [usize; 4] = [8, 13, 18, 23];
        let id = text.trim();
        ensure!(
            id.len() == UUID_LENGTH
                && id.bytes().enumerate().all(|(index, byte)| {
                    if HYPHENS.contains(&index) {
                        byte == b'-'
                    } else {
                        byte.is_ascii_hexdigit()
                    }
                }),
            "invalid boot identity"
        );
        Ok(Self(id.to_owned()))
    }
}

/// The fault conditions observed on a link, holding at least one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Symptoms {
    failed: bool,
    missing_lease: bool,
    missing_route: bool,
}

impl Symptoms {
    fn new(failed: bool, missing_lease: bool, missing_route: bool) -> Option<Self> {
        (failed || missing_lease || missing_route).then_some(Self {
            failed,
            missing_lease,
            missing_route,
        })
    }
}

impl fmt::Display for Symptoms {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<_> = [
            (self.failed, "failed state"),
            (self.missing_lease, "no DHCPv4 address"),
            (self.missing_route, "no IPv4 default route"),
        ]
        .into_iter()
        .filter_map(|(present, name)| present.then_some(name))
        .collect();
        formatter.write_str(&names.join(", "))
    }
}

/// Why `networkctl status` gave no usable description of the link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unavailable {
    Failed,
    TimedOut,
    Unreadable,
}

impl fmt::Display for Unavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Failed => "networkctl status failed",
            Self::TimedOut => "networkctl status timed out",
            Self::Unreadable => "networkctl status returned an unreadable description",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    Observed(Symptoms),
    /// An unresponsive networkd can't report the link, so the missing report is the fault.
    StatusUnavailable(Unavailable),
}

impl fmt::Display for Fault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Observed(symptoms) => write!(formatter, "{symptoms}"),
            Self::StatusUnavailable(cause) => {
                write!(formatter, "networkd status unavailable ({cause})")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Health {
    Healthy,
    /// networkd still manages the link, which has no carrier.
    NoCarrier,
    Faulty(Fault),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Stage {
    Reconfigured,
    Restarted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Outcome {
    Pending,
    Recovered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Round {
    started: Uptime,
    /// The minimum interval between the previous round's start and this one's.
    spacing: Seconds,
    stage: Stage,
    outcome: Outcome,
}

impl Round {
    fn pending(&self) -> bool {
        self.outcome == Outcome::Pending
    }

    /// Ten minutes after a recovered round; double this round's spacing, up to an hour, after an unsuccessful one.
    fn next_spacing(&self) -> Seconds {
        match self.outcome {
            Outcome::Recovered => BASE_SPACING,
            Outcome::Pending => Seconds(self.spacing.0.saturating_mul(2).min(MAX_SPACING.0)),
        }
    }

    fn next_start(&self) -> Uptime {
        self.started.after(self.next_spacing())
    }

    /// The fault that started this round persisted through the escalation delay.
    fn escalates(&self, fault_since: Uptime, now: Uptime) -> bool {
        self.pending()
            && self.stage == Stage::Reconfigured
            && fault_since <= self.started
            && now >= self.started.after(ESCALATION_DELAY)
    }
}

/// Recovery progress within one boot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Recovery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fault_since: Option<Uptime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    round: Option<Round>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    boot: BootId,
    recovery: Recovery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Reconfigure,
    Restart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RestartCause {
    Persisted,
    ReconfigureFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Priority {
    Error,
    Warning,
    Notice,
}

impl Priority {
    /// The syslog level that systemd reads from a `<N>` line prefix.
    pub(crate) fn level(self) -> u8 {
        match self {
            Self::Error => 3,
            Self::Warning => 4,
            Self::Notice => 5,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Detected(Fault),
    CarrierLost,
    Recovered,
    Reconfiguring { next: Seconds },
    Restarting(RestartCause),
    DiscardedState,
}

impl Event {
    pub(crate) fn priority(self) -> Priority {
        match self {
            Self::Detected(_)
            | Self::Reconfiguring { .. }
            | Self::Restarting(_)
            | Self::DiscardedState => Priority::Warning,
            Self::CarrierLost | Self::Recovered => Priority::Notice,
        }
    }
}

impl fmt::Display for Event {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Detected(fault) => write!(
                formatter,
                "{INTERFACE} fault detected: {fault}; recovery starts if it lasts {} minutes",
                FAULT_GRACE.minutes()
            ),
            Self::CarrierLost => write!(
                formatter,
                "{INTERFACE} has no carrier; recovery waits while networkd manages the link"
            ),
            Self::Recovered => write!(
                formatter,
                "{INTERFACE} recovered with a DHCPv4 address and an IPv4 default route"
            ),
            Self::Reconfiguring { next } => write!(
                formatter,
                "{INTERFACE} fault lasted {} minutes: running networkctl reconfigure {INTERFACE}; a persistent fault gets another round after {} minutes",
                FAULT_GRACE.minutes(),
                next.minutes()
            ),
            Self::Restarting(RestartCause::Persisted) => write!(
                formatter,
                "{INTERFACE} fault persisted {} minutes after reconfiguration: restarting systemd-networkd.service",
                ESCALATION_DELAY.minutes()
            ),
            Self::Restarting(RestartCause::ReconfigureFailed) => write!(
                formatter,
                "networkctl reconfigure {INTERFACE} failed: restarting systemd-networkd.service"
            ),
            Self::DiscardedState => {
                write!(formatter, "discarded unreadable network recovery state")
            }
        }
    }
}

/// The state to persist before running the action, and the journal events to report.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Step {
    pub(crate) state: Recovery,
    pub(crate) events: Vec<Event>,
    pub(crate) action: Option<Action>,
}

/// Restores the progress saved during the current boot.
pub(crate) fn resume(saved: Option<&[u8]>, boot: &BootId) -> (Recovery, Option<Event>) {
    match saved.map(serde_json::from_slice::<Saved>) {
        None => (Recovery::default(), None),
        Some(Ok(saved)) if saved.boot == *boot => (saved.recovery, None),
        Some(Ok(_)) => (Recovery::default(), None),
        Some(Err(_)) => (Recovery::default(), Some(Event::DiscardedState)),
    }
}

/// Serializes progress worth keeping, or `None` when nothing needs to be kept.
pub(crate) fn save(recovery: &Recovery, boot: &BootId) -> Result<Option<String>> {
    if *recovery == Recovery::default() {
        return Ok(None);
    }
    Ok(Some(serde_json::to_string(&Saved {
        boot: boot.clone(),
        recovery: recovery.clone(),
    })?))
}

pub(crate) fn decide(state: &Recovery, health: Health, now: Uptime) -> Step {
    let mut next = state.clone();
    let mut events = Vec::new();
    let mut action = None;
    match health {
        Health::Healthy => {
            let pending = next.round.as_ref().is_some_and(Round::pending);
            if next.fault_since.take().is_some() || pending {
                events.push(Event::Recovered);
            }
            if let Some(round) = &mut next.round {
                round.outcome = Outcome::Recovered;
            }
            if next.round.is_some_and(|round| now >= round.next_start()) {
                next.round = None;
            }
        }
        Health::NoCarrier => {
            if next.fault_since.take().is_some() {
                events.push(Event::CarrierLost);
            }
        }
        Health::Faulty(fault) => match next.fault_since {
            None => {
                next.fault_since = Some(now);
                events.push(Event::Detected(fault));
            }
            Some(since) => {
                if let Some(round) = next
                    .round
                    .as_mut()
                    .filter(|round| round.escalates(since, now))
                {
                    round.stage = Stage::Restarted;
                    events.push(Event::Restarting(RestartCause::Persisted));
                    action = Some(Action::Restart);
                } else if now >= since.after(FAULT_GRACE)
                    && next.round.is_none_or(|round| now >= round.next_start())
                {
                    let round = Round {
                        started: now,
                        spacing: next
                            .round
                            .map_or(BASE_SPACING, |round| round.next_spacing()),
                        stage: Stage::Reconfigured,
                        outcome: Outcome::Pending,
                    };
                    events.push(Event::Reconfiguring {
                        next: round.next_spacing(),
                    });
                    next.round = Some(round);
                    action = Some(Action::Reconfigure);
                }
            }
        },
    }
    Step {
        state: next,
        events,
        action,
    }
}

/// Moves a round whose reconfiguration failed straight to a networkd restart.
pub(crate) fn escalate(state: &Recovery) -> Step {
    let mut next = state.clone();
    let restart = next
        .round
        .as_mut()
        .filter(|round| round.pending() && round.stage == Stage::Reconfigured)
        .map(|round| round.stage = Stage::Restarted)
        .is_some();
    Step {
        state: next,
        events: if restart {
            vec![Event::Restarting(RestartCause::ReconfigureFailed)]
        } else {
            Vec::new()
        },
        action: restart.then_some(Action::Restart),
    }
}

/// Saves each changed state before its action and reports the step's events.
/// A failed reconfigure escalates to a restart in the same round.
pub(crate) fn carry_out(
    mut step: Step,
    previous: &Recovery,
    mut save: impl FnMut(&Recovery) -> Result<()>,
    mut report: impl FnMut(Priority, String),
    mut execute: impl FnMut(Action) -> Result<()>,
) -> Result<()> {
    let mut previous = previous.clone();
    loop {
        if step.state != previous {
            save(&step.state)?;
        }
        for event in &step.events {
            report(event.priority(), event.to_string());
        }
        match step.action {
            None => return Ok(()),
            Some(Action::Restart) => {
                return execute(Action::Restart).context("restart systemd-networkd.service");
            }
            Some(Action::Reconfigure) => {
                let Err(error) = execute(Action::Reconfigure) else {
                    return Ok(());
                };
                report(Priority::Error, format!("{error:#}"));
                let escalated = escalate(&step.state);
                previous = std::mem::replace(&mut step, escalated).state;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Action, BootId, Event, Fault, Health, Priority, Recovery, RestartCause, Seconds, Stage,
        Step, Symptoms, Unavailable, Uptime, carry_out, decide, escalate, resume, save,
    };
    use anyhow::{Context, Result, bail};
    use std::cell::RefCell;

    #[derive(Debug, PartialEq, Eq)]
    enum Effect {
        Save(Option<Stage>),
        Report(Priority),
        Execute(Action),
    }

    /// Carries out a step and records each effect in order; `fails` lists the actions that fail.
    fn effects(step: Step, previous: &Recovery, fails: &[Action]) -> (Result<()>, Vec<Effect>) {
        let log = RefCell::new(Vec::new());
        let result = carry_out(
            step,
            previous,
            |state| {
                log.borrow_mut()
                    .push(Effect::Save(state.round.map(|round| round.stage)));
                Ok(())
            },
            |priority, _| log.borrow_mut().push(Effect::Report(priority)),
            |action| {
                log.borrow_mut().push(Effect::Execute(action));
                if fails.contains(&action) {
                    bail!("{action:?} failed");
                }
                Ok(())
            },
        );
        (result, log.into_inner())
    }

    fn faulty() -> Health {
        Health::Faulty(Fault::Observed(Symptoms {
            failed: true,
            missing_lease: false,
            missing_route: false,
        }))
    }

    fn at(state: &Recovery, health: Health, seconds: u64) -> Step {
        decide(state, health, Uptime(seconds))
    }

    /// Feeds a persistent fault every 30 seconds and returns the times of each action.
    fn persistent_fault(until: u64) -> Vec<(u64, Action)> {
        let mut state = Recovery::default();
        let mut actions = Vec::new();
        for seconds in (0..=until).step_by(30) {
            let step = at(&state, faulty(), seconds);
            if let Some(action) = step.action {
                actions.push((seconds, action));
            }
            state = step.state;
        }
        actions
    }

    fn boot() -> Result<BootId> {
        BootId::parse("0f5e9c1a-3b7d-4e2f-9a6c-1d8b2e4f6a70\n")
    }

    #[test]
    fn a_healthy_link_without_history_produces_no_events_or_actions() {
        let step = at(&Recovery::default(), Health::Healthy, 600);
        assert_eq!(step.state, Recovery::default());
        assert!(step.events.is_empty());
        assert_eq!(step.action, None);
        let (result, effects) = effects(step, &Recovery::default(), &[]);
        assert!(result.is_ok());
        assert_eq!(effects, []);
    }

    #[test]
    fn a_round_is_saved_before_networkctl_runs() {
        let detected = at(&Recovery::default(), faulty(), 0).state;
        let (result, effects) = effects(at(&detected, faulty(), 180), &detected, &[]);
        assert!(result.is_ok());
        assert_eq!(
            effects,
            [
                Effect::Save(Some(Stage::Reconfigured)),
                Effect::Report(Priority::Warning),
                Effect::Execute(Action::Reconfigure),
            ]
        );
    }

    #[test]
    fn a_failed_reconfigure_saves_the_escalation_before_restarting() {
        let detected = at(&Recovery::default(), faulty(), 0).state;
        let (result, effects) = effects(
            at(&detected, faulty(), 180),
            &detected,
            &[Action::Reconfigure],
        );
        assert!(result.is_ok());
        assert_eq!(
            effects,
            [
                Effect::Save(Some(Stage::Reconfigured)),
                Effect::Report(Priority::Warning),
                Effect::Execute(Action::Reconfigure),
                Effect::Report(Priority::Error),
                Effect::Save(Some(Stage::Restarted)),
                Effect::Report(Priority::Warning),
                Effect::Execute(Action::Restart),
            ]
        );
    }

    #[test]
    fn a_failed_restart_fails_the_run_after_saving_its_round() {
        let detected = at(&Recovery::default(), faulty(), 0).state;
        let round = at(&detected, faulty(), 180).state;
        let (result, effects) = effects(at(&round, faulty(), 300), &round, &[Action::Restart]);
        assert!(result.is_err());
        assert_eq!(
            effects,
            [
                Effect::Save(Some(Stage::Restarted)),
                Effect::Report(Priority::Warning),
                Effect::Execute(Action::Restart),
            ]
        );
    }

    #[test]
    fn a_fault_starts_a_round_only_after_three_minutes() {
        let first = at(&Recovery::default(), faulty(), 1000);
        assert_eq!(
            first.events,
            [Event::Detected(match faulty() {
                Health::Faulty(fault) => fault,
                _ => unreachable!("fixture is faulty"),
            })]
        );
        assert_eq!(first.action, None);
        let early = at(&first.state, faulty(), 1179);
        assert_eq!((early.action, early.events.len()), (None, 0));
        let due = at(&first.state, faulty(), 1180);
        assert_eq!(due.action, Some(Action::Reconfigure));
        assert_eq!(
            due.events,
            [Event::Reconfiguring {
                next: Seconds(1200)
            }]
        );
    }

    #[test]
    fn the_saved_round_prevents_a_repeated_reconfigure_after_an_interrupted_run() {
        let detected = at(&Recovery::default(), faulty(), 0).state;
        let round = at(&detected, faulty(), 180);
        assert_eq!(round.action, Some(Action::Reconfigure));
        let next = at(&round.state, faulty(), 210);
        assert_eq!(next.action, None);
    }

    #[test]
    fn a_fault_two_minutes_after_reconfigure_restarts_networkd_once() {
        let detected = at(&Recovery::default(), faulty(), 0).state;
        let round = at(&detected, faulty(), 180).state;
        assert_eq!(at(&round, faulty(), 299).action, None);
        let restart = at(&round, faulty(), 300);
        assert_eq!(restart.action, Some(Action::Restart));
        assert_eq!(restart.events, [Event::Restarting(RestartCause::Persisted)]);
        assert_eq!(at(&restart.state, faulty(), 330).action, None);
    }

    #[test]
    fn a_failed_reconfigure_restarts_networkd_in_the_same_round() {
        let detected = at(&Recovery::default(), faulty(), 0).state;
        let round = at(&detected, faulty(), 180).state;
        let restart = escalate(&round);
        assert_eq!(restart.action, Some(Action::Restart));
        assert_eq!(
            restart.events,
            [Event::Restarting(RestartCause::ReconfigureFailed)]
        );
        assert_eq!(at(&restart.state, faulty(), 300).action, None);
    }

    #[test]
    fn a_persistent_fault_backs_off_to_hourly_rounds_without_stopping() {
        let actions = persistent_fault(12 * 3600);
        let starts: Vec<_> = actions
            .iter()
            .filter(|(_, action)| *action == Action::Reconfigure)
            .map(|(seconds, _)| *seconds)
            .collect();
        let gaps: Vec<_> = starts.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert_eq!(&gaps[..4], [1200, 2400, 3600, 3600]);
        assert!(gaps.iter().all(|gap| *gap <= 3600));
        assert!(starts.len() >= 12, "rounds stopped after {starts:?}");
        let restarts = actions
            .iter()
            .filter(|(_, action)| *action == Action::Restart)
            .count();
        assert_eq!(restarts, starts.len());
    }

    #[test]
    fn rounds_start_at_least_ten_minutes_apart_after_a_recovery() {
        let detected = at(&Recovery::default(), faulty(), 0).state;
        let round = at(&detected, faulty(), 180).state;
        let recovered = at(&round, Health::Healthy, 210);
        assert_eq!(recovered.events, [Event::Recovered]);
        assert_eq!(recovered.action, None);
        let relapse = at(&recovered.state, faulty(), 240).state;
        assert_eq!(at(&relapse, faulty(), 420).action, None);
        assert_eq!(at(&relapse, faulty(), 779).action, None);
        let next = at(&relapse, faulty(), 780);
        assert_eq!(next.action, Some(Action::Reconfigure));
        assert_eq!(
            next.events,
            [Event::Reconfiguring {
                next: Seconds(1200)
            }]
        );
    }

    #[test]
    fn a_recovered_link_forgets_the_round_once_its_spacing_passes() {
        let detected = at(&Recovery::default(), faulty(), 0).state;
        let round = at(&detected, faulty(), 180).state;
        let recovered = at(&round, Health::Healthy, 210).state;
        let quiet = at(&recovered, Health::Healthy, 780);
        assert_eq!(quiet.state, Recovery::default());
        assert!(quiet.events.is_empty());
    }

    #[test]
    fn missing_carrier_on_a_managed_link_pauses_detection_without_action() {
        let detected = at(&Recovery::default(), faulty(), 0).state;
        let unplugged = at(&detected, Health::NoCarrier, 120);
        assert_eq!(unplugged.events, [Event::CarrierLost]);
        assert_eq!(unplugged.action, None);
        assert_eq!(at(&unplugged.state, Health::NoCarrier, 900).action, None);
        assert!(
            at(&unplugged.state, Health::NoCarrier, 900)
                .events
                .is_empty()
        );
        let replugged = at(&unplugged.state, faulty(), 930);
        assert_eq!(replugged.action, None);
        assert_eq!(at(&replugged.state, faulty(), 1109).action, None);
        assert_eq!(
            at(&replugged.state, faulty(), 1110).action,
            Some(Action::Reconfigure)
        );
    }

    #[test]
    fn a_carrier_gap_ends_the_round_instead_of_escalating_it() {
        let detected = at(&Recovery::default(), faulty(), 0).state;
        let round = at(&detected, faulty(), 180).state;
        let unplugged = at(&round, Health::NoCarrier, 210).state;
        let replugged = at(&unplugged, faulty(), 240).state;
        assert_eq!(at(&replugged, faulty(), 300).action, None);
        assert_eq!(at(&replugged, faulty(), 1379).action, None);
        assert_eq!(
            at(&replugged, faulty(), 1380).action,
            Some(Action::Reconfigure)
        );
    }

    #[test]
    fn saved_progress_belongs_to_its_boot() -> Result<()> {
        let detected = at(&Recovery::default(), faulty(), 0).state;
        let round = at(&detected, faulty(), 180).state;
        let text = save(&round, &boot()?)?.context("an active round must be saved")?;
        assert_eq!(resume(Some(text.as_bytes()), &boot()?), (round, None));
        let other = BootId::parse("a1b2c3d4-0000-4000-8000-123456789abc")?;
        assert_eq!(
            resume(Some(text.as_bytes()), &other),
            (Recovery::default(), None)
        );
        assert_eq!(resume(None, &boot()?), (Recovery::default(), None));
        assert_eq!(save(&Recovery::default(), &boot()?)?, None);
        Ok(())
    }

    #[test]
    fn unreadable_progress_restarts_recovery_and_is_reported() -> Result<()> {
        for text in [
            b"".as_slice(),
            b"{",
            b"{\"boot\":\"x\"}",
            b"{\"boot\":\"0f5e9c1a-3b7d-4e2f-9a6c-1d8b2e4f6a70\",\"recovery\":{\"round\":{\"started\":1}}}",
            b"\xff\xfe{}",
        ] {
            assert_eq!(
                resume(Some(text), &boot()?),
                (Recovery::default(), Some(Event::DiscardedState)),
                "{}",
                String::from_utf8_lossy(text)
            );
        }
        Ok(())
    }

    #[test]
    fn reads_boot_relative_time_and_boot_identity() -> Result<()> {
        assert_eq!(Uptime::parse("12345.67 45678.90\n")?, Uptime(12345));
        for invalid in ["", "abc 1.0", "-1.0 2.0"] {
            assert!(Uptime::parse(invalid).is_err(), "{invalid}");
        }
        boot()?;
        for invalid in ["", "not-a-boot-id", "0f5e9c1a-3b7d-4e2f-9a6c-1d8b2e4f6a7g"] {
            assert!(BootId::parse(invalid).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn journal_entries_name_every_symptom() -> Result<()> {
        let symptoms = Symptoms::new(true, true, true).context("symptoms")?;
        assert_eq!(
            symptoms.to_string(),
            "failed state, no DHCPv4 address, no IPv4 default route"
        );
        assert_eq!(Symptoms::new(false, false, false), None);
        Ok(())
    }

    #[test]
    fn journal_entries_name_why_the_status_was_unavailable() {
        for (cause, reason) in [
            (Unavailable::Failed, "networkctl status failed"),
            (Unavailable::TimedOut, "networkctl status timed out"),
            (
                Unavailable::Unreadable,
                "networkctl status returned an unreadable description",
            ),
        ] {
            assert_eq!(
                Fault::StatusUnavailable(cause).to_string(),
                format!("networkd status unavailable ({reason})")
            );
        }
    }

    #[test]
    fn an_unavailable_status_follows_the_fault_rules_under_its_own_reason() {
        let unavailable = Health::Faulty(Fault::StatusUnavailable(Unavailable::TimedOut));
        let detected = at(&Recovery::default(), unavailable, 0);
        assert_eq!(
            detected
                .events
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                "eth0 fault detected: networkd status unavailable (networkctl status timed out); recovery starts if it lasts 3 minutes"
            ]
        );
        assert_eq!(at(&detected.state, unavailable, 179).action, None);
        let round = at(&detected.state, unavailable, 180);
        assert_eq!(round.action, Some(Action::Reconfigure));
        let (result, effects) = effects(round, &detected.state, &[Action::Reconfigure]);
        assert!(result.is_ok());
        assert_eq!(effects.last(), Some(&Effect::Execute(Action::Restart)));
    }
}
