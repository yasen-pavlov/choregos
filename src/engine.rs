use crate::{
    action::{
        Action, Decision, DriftDetail, Field, IdentifyQueries, Outcome, ServiceKind, TimerKind,
        Trigger, Verdict, VerdictUpdate, Via,
    },
    cec::{
        bus::{BusModel, IdentityChange, LearnedIdentity},
        frame::Frame,
        opcode::{
            ACTIVE_SOURCE, CEC_VERSION, DEVICE_VENDOR_ID, GET_CEC_VERSION, GET_MENU_LANGUAGE,
            GIVE_DEVICE_POWER_STATUS, GIVE_OSD_NAME, IMAGE_VIEW_ON, INACTIVE_SOURCE, PLAY,
            PLAY_MODE_STILL, REPORT_PHYSICAL_ADDRESS, REPORT_POWER_STATUS, SET_MENU_LANGUAGE,
            SET_OSD_NAME, STANDBY, TEXT_VIEW_ON, USER_CONTROL_PRESSED,
        },
    },
    config::{Config, PowerEvent, Presence, StartWake, Takeover},
    identity::{self, Resolution},
    state::{
        BusPower, Command, ConsoleState, DirectPower, Mode, ProbeReading, RolePower, RoomIntent,
        RoomPower, ShowError, ShowOutcome,
    },
};
use chrono::{DateTime, Timelike, Utc};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

mod expectations;
mod identity_rows;
mod start;
mod stream_path;
use expectations::PendingDecision;
use stream_path::{StreamPathClaim, StreamPathTv};
/// HA attributes read by the decision engine and therefore needed in replay traces.
pub const HA_ATTRS: &[&str] = &["source"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendStatus {
    Ack,
    Nack,
    ArbLost,
    LineError,
    Busy,
}

#[derive(Clone, Debug)]
pub enum Event {
    Frame(Frame),
    SendResult {
        to: u8,
        data: Vec<u8>,
        status: SendStatus,
        attempts: Option<u8>,
    },
    BridgeOnline,
    BridgeOffline,
    HaState {
        entity: String,
        state: String,
        attrs: BTreeMap<String, Value>,
        changed: Option<DateTime<Utc>>,
        updated: Option<DateTime<Utc>>,
    },
    TvPower {
        state: DirectPower,
        at: DateTime<Utc>,
    },
    TvDirectUnavailable,
    ReceiverPower {
        state: DirectPower,
        at: DateTime<Utc>,
        source_code: Option<String>,
    },
    ConsolePower {
        role: String,
        state: ConsoleState,
        at: DateTime<Utc>,
    },
    Tick,
    Command(Command),
    ConfigReloaded(Arc<Config>),
    ServiceStarted,
}
#[derive(Clone, Debug)]
pub struct RoleState {
    pub power: RolePower,
    pub last_event: Option<String>,
    pub direct: Option<(ConsoleState, DateTime<Utc>)>,
    pub on_since: Option<Instant>,
    probe_sent_at: Option<Instant>,
    probe_run: Option<(ConsoleState, Instant)>,
    awake_at: Option<Instant>,
    start: Option<StartEvidence>,
    start_baseline: Option<(Instant, Instant)>,
    start_first: Option<Instant>,
    poll_at: Option<Instant>,
    awaiting: bool,
    misses: u32,
}
impl Default for RoleState {
    fn default() -> Self {
        Self {
            power: RolePower::Off,
            last_event: None,
            direct: None,
            on_since: None,
            probe_sent_at: None,
            probe_run: None,
            awake_at: None,
            start: None,
            start_baseline: None,
            start_first: None,
            poll_at: None,
            awaiting: false,
            misses: 0,
        }
    }
}

#[derive(Clone, Debug)]
struct StartEvidence {
    at: Instant,
    last_standby: Instant,
    state: StartState,
    late_repeats: u8,
    last_late: Option<Instant>,
}

#[derive(Clone, Debug)]
enum StartState {
    Pending,
    Woke {
        decision: u64,
    },
    Superseded,
    Confirmed {
        decision: Option<u64>,
    },
    Rejected {
        decision: Option<u64>,
        winner: String,
    },
}

/// Current consecutive direct samples; timestamps date query send, not receipt.
#[derive(Clone, Copy, Debug)]
struct DirectRun {
    state: DirectPower,
    start: DateTime<Utc>,
    last: DateTime<Utc>,
    previous: Option<DateTime<Utc>>,
    count: u32,
}

impl DirectRun {
    fn observe(run: &mut Option<Self>, state: DirectPower, at: DateTime<Utc>) {
        if let Some(current) = run {
            if at < current.last {
                return;
            }
            if current.state == state {
                current.count = current.count.saturating_add(1);
                current.previous = Some(current.last);
                current.last = at;
                return;
            }
        }
        *run = Some(Self {
            state,
            start: at,
            last: at,
            previous: None,
            count: 1,
        });
    }

    fn sustained(self, tv: bool) -> bool {
        if self.state == DirectPower::Unreachable {
            tv && self.count >= 2
        } else {
            self.count >= 3 && self.last - self.start >= chrono::Duration::seconds(4)
        }
    }

    fn evidence_at(self) -> DateTime<Utc> {
        if self.state == DirectPower::Unreachable {
            self.last
        } else {
            self.start
        }
    }
}
#[derive(Clone, Debug, Default)]
pub struct HaState {
    pub state: String,
    pub attrs: BTreeMap<String, Value>,
    pub changed: Option<DateTime<Utc>>,
    pub updated: Option<DateTime<Utc>>,
}

struct StandbyVerification {
    la: u8,
    role: String,
    frames: &'static [&'static [u8]],
    deadline: Instant,
    attempts: u8,
    sent: u8,
    acked: bool,
    nacked: u8,
    parent: Option<u64>,
}

enum VerificationResult {
    Cancelled,
    Confirmed,
    Exhausted,
}

impl StandbyVerification {
    fn actions(la: u8, frames: &[&[u8]]) -> Vec<Action> {
        frames
            .iter()
            .map(|data| Action::CecSend {
                to: la,
                data: data.to_vec(),
            })
            .collect()
    }
}

/// Event provenance keeps raw CEC bytes inline; only recorded rows allocate hex.
enum DecisionTrigger {
    Frame {
        from: u8,
        to: u8,
        data: [u8; 15],
        len: usize,
    },
    Command(Command),
    Timer(TimerKind),
    Service(ServiceKind),
    Observation(Via),
}

impl DecisionTrigger {
    fn from_event(event: &Event) -> Option<Self> {
        match event {
            Event::Frame(frame) => {
                let mut data = [0; 15];
                let mut len = 0;
                for byte in frame.opcode.iter().chain(&frame.params) {
                    data[len] = *byte;
                    len += 1;
                }
                Some(Self::Frame {
                    from: frame.from,
                    to: frame.to,
                    data,
                    len,
                })
            }
            Event::Command(command) => Some(Self::Command(command.clone())),
            Event::ServiceStarted => Some(Self::Service(ServiceKind::Started)),
            Event::ConsolePower { .. } => Some(Self::Observation(Via::Ps5)),
            Event::Tick
            | Event::HaState { .. }
            | Event::TvPower { .. }
            | Event::TvDirectUnavailable
            | Event::ReceiverPower { .. }
            | Event::SendResult { .. }
            | Event::BridgeOnline
            | Event::ConfigReloaded(_)
            | Event::BridgeOffline => None,
        }
    }

    fn recorded(&self) -> Trigger {
        match self {
            Self::Frame {
                from,
                to,
                data,
                len,
            } => Trigger::Frame {
                from: *from,
                to: *to,
                data: hex::encode_upper(&data[..*len]),
            },
            Self::Command(command) => Trigger::Command {
                command: command.clone(),
            },
            Self::Timer(name) => Trigger::Timer { name: *name },
            Self::Service(name) => Trigger::Service { name: *name },
            Self::Observation(source) => Trigger::Observation { source: *source },
        }
    }
}

#[derive(Default)]
struct DriftTrack {
    since: Option<(Instant, DateTime<Utc>)>,
    intended: Option<String>,
    sample: Option<(DateTime<Utc>, String)>,
    open: Option<DriftDetail>,
}

impl DriftTrack {
    fn newer_than_onset(&self, at: DateTime<Utc>) -> bool {
        self.sample
            .as_ref()
            .is_none_or(|(opened_at, _)| at > *opened_at)
    }

    fn disagreement_since(
        &mut self,
        now: Instant,
        wall: DateTime<Utc>,
        at: DateTime<Utc>,
        observed: &str,
    ) -> (Instant, DateTime<Utc>) {
        let changed = self
            .sample
            .as_ref()
            .is_none_or(|(_, value)| value != observed);
        if self.since.is_none() || changed {
            self.since = Some((now, wall));
        }
        // Until onset, retain the newest disagreeing sample without restarting
        // continuous same-value grace. Once open, drift_onset leaves it frozen.
        match &mut self.sample {
            Some((previous_at, value)) => {
                *previous_at = at;
                if value != observed {
                    value.clear();
                    value.push_str(observed);
                }
            }
            sample => *sample = Some((at, observed.into())),
        }
        *self.since.get_or_insert((now, wall))
    }
}

#[derive(Clone, Copy, Default)]
struct DriftInput {
    tv_direct: bool,
    tv_ha: bool,
    receiver_ha: bool,
    receiver_direct: bool,
}

impl DriftInput {
    fn from_event(event: &Event, config: &Config) -> Self {
        match event {
            Event::TvPower { .. } => Self {
                tv_direct: true,
                ..Self::default()
            },
            Event::ReceiverPower { .. } => Self {
                receiver_direct: true,
                ..Self::default()
            },
            Event::HaState { entity, .. } => Self {
                tv_ha: entity == &config.tv.entity,
                receiver_ha: entity == &config.receiver.entity,
                ..Self::default()
            },
            _ => Self::default(),
        }
    }

    fn is_sample(self, subject: &str, via: Via) -> bool {
        match (subject, via) {
            ("tv", Via::TvDirect) => self.tv_direct,
            ("tv", Via::Ha) => self.tv_ha,
            ("receiver", Via::Ha) => self.receiver_ha,
            ("receiver", Via::Denon) => self.receiver_direct,
            _ => false,
        }
    }
}

const DRIFT_FIELDS: [(&str, Field); 3] = [
    ("tv", Field::Power),
    ("receiver", Field::Power),
    ("receiver", Field::Source),
];

pub struct Engine {
    pub config: Arc<Config>,
    pub bus: BusModel,
    pub identity: Resolution,
    pub roles: BTreeMap<String, RoleState>,
    pub ha: BTreeMap<String, HaState>,
    pub intent: RoomIntent,
    pub tv_direct: Option<(DirectPower, DateTime<Utc>)>,
    pub receiver_direct: Option<(DirectPower, DateTime<Utc>)>,
    tv_last_usable: Option<(DirectPower, DateTime<Utc>)>,
    receiver_last_usable: Option<(DirectPower, DateTime<Utc>)>,
    tv_run: Option<DirectRun>,
    receiver_run: Option<DirectRun>,
    tv_direct_unavailable: bool,
    tv_unreachable_streak: u8,
    pub bridge_online: bool,
    pub warming: bool,
    pub decisions: Vec<Decision>,
    pub next_decision_id: u64,
    pub verdicts: Vec<VerdictUpdate>,
    pending_decisions: BTreeMap<u64, PendingDecision>,
    drift_tracks: [DriftTrack; 3],
    stopped_roles: Vec<String>,
    now: Instant,
    wall: DateTime<Utc>,
    trigger: Option<DecisionTrigger>,
    warm_until: Instant,
    off_at: Option<Instant>,
    settle: Option<(Instant, String, bool, u64)>,
    show_busy_until: Option<Instant>,
    stream_path: Option<StreamPathClaim>,
    stream_path_tv: StreamPathTv,
    standby_verifications: Vec<StandbyVerification>,
    signals: BTreeMap<u8, Vec<PowerEvent>>,
    resync_at: Option<Instant>,
    startup_held: BTreeMap<(u8, u8), Frame>,
    startup_ignored: bool,
}
impl Engine {
    pub fn new(
        config: Config,
        now: Instant,
        restored: Vec<LearnedIdentity>,
        next_decision_id: u64,
    ) -> Self {
        let roles = config
            .device
            .iter()
            .map(|d| (d.role.clone(), RoleState::default()))
            .collect();
        let mut bus = BusModel::new(
            config.bridge.logical_address(),
            config.timing.identify_retry_s,
            Self::required_queries(&config),
        );
        bus.restore(restored, now);
        let identity = identity::resolve(&config.device, &bus);
        Self {
            bus,
            config: Arc::new(config),
            identity,
            roles,
            ha: BTreeMap::new(),
            intent: RoomIntent::default(),
            tv_direct: None,
            receiver_direct: None,
            tv_last_usable: None,
            receiver_last_usable: None,
            tv_run: None,
            receiver_run: None,
            tv_direct_unavailable: false,
            tv_unreachable_streak: 0,
            bridge_online: false,
            warming: true,
            decisions: vec![],
            next_decision_id,
            trigger: None,
            verdicts: vec![],
            pending_decisions: BTreeMap::new(),
            drift_tracks: std::array::from_fn(|_| DriftTrack::default()),
            stopped_roles: vec![],
            now,
            wall: DateTime::<Utc>::UNIX_EPOCH,
            warm_until: now + Duration::from_secs(3),
            off_at: None,
            settle: None,
            show_busy_until: None,
            stream_path: None,
            stream_path_tv: StreamPathTv::default(),
            standby_verifications: vec![],
            signals: BTreeMap::new(),
            resync_at: None,
            startup_held: BTreeMap::new(),
            startup_ignored: false,
        }
    }
    fn required_queries(config: &Config) -> IdentifyQueries {
        IdentifyQueries {
            physical: true,
            vendor: config
                .device
                .iter()
                .any(|device| device.matches.vendor.is_some()),
            osd: config
                .device
                .iter()
                .any(|device| device.matches.osd.is_some()),
        }
    }

    /// A pending release that would actually turn the room off.
    /// During warm-up the timer cannot act before `warm_until`.
    pub fn off_deadline(&self) -> Option<Instant> {
        self.off_at
            .filter(|_| self.room_can_turn_off())
            .map(|deadline| {
                if self.warming {
                    deadline.max(self.warm_until)
                } else {
                    deadline
                }
            })
    }

    fn room_can_turn_off(&self) -> bool {
        self.roles.iter().all(|(role, state)| {
            self.identity.blocked.contains(role) || state.power == RolePower::Off
        })
    }

    pub fn resync_running(&self, now: Instant) -> bool {
        self.resync_at
            .is_some_and(|at| now.saturating_duration_since(at) < start::RESYNC_WINDOW)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let identify = self
            .bridge_online
            .then(|| self.bus.next_identify_deadline())
            .flatten();
        if self.warming {
            return [
                Some(self.warm_until),
                identify,
                self.start_deadline(),
                self.resync_deadline(),
            ]
            .into_iter()
            .flatten()
            .chain(
                self.pending_decisions
                    .values()
                    .flat_map(|pending| pending.deadlines()),
            )
            .min();
        }
        self.roles
            .iter()
            .filter(|(role, _)| self.bridge_online && !self.identity.blocked.contains(*role))
            .filter_map(|(_, r)| r.poll_at)
            .chain(self.off_at)
            .chain(self.settle.as_ref().map(|s| s.0))
            .chain(self.stream_path_deadline())
            .chain(
                self.standby_verifications
                    .iter()
                    .map(|pending| pending.deadline),
            )
            .chain(identify)
            .chain(
                self.pending_decisions
                    .values()
                    .flat_map(|pending| pending.deadlines()),
            )
            .chain(self.drift_deadlines())
            .chain(self.start_deadline())
            .chain(self.resync_deadline())
            .min()
    }
    pub fn handle(&mut self, event: Event, now: Instant, wall: DateTime<Utc>) -> Vec<Action> {
        self.decisions.clear();
        self.verdicts.clear();
        if let Event::Command(Command::Show(role)) = &event
            && self.validate_show(role, now) != Ok(ShowOutcome::Taken)
        {
            // A hand-fed or replayed refusal cannot advance even unrelated timers.
            return vec![];
        }
        self.stopped_roles.clear();
        self.now = now;
        self.wall = wall;
        self.trigger = DecisionTrigger::from_event(&event);
        let drift_input = DriftInput::from_event(&event, &self.config);
        self.settle_due_independent(now);
        let was_warming = self.warming;
        if self.warming && now >= self.warm_until {
            self.warming = false;
        }
        let command_reason = match &event {
            Event::Command(command) => Some(Self::command_reason(command)),
            _ => None,
        };
        let mut actions = match event {
            Event::BridgeOnline => self.handle_bridge_online(now),
            Event::ServiceStarted => {
                self.record(None, None, None, "service_started", vec![], None);
                vec![]
            }
            Event::BridgeOffline => self.handle_bridge_offline(),
            Event::TvPower { state, at } => {
                self.observe_tv_power(state, at);
                vec![]
            }
            Event::TvDirectUnavailable => {
                self.handle_tv_direct_unavailable();
                vec![]
            }
            Event::ReceiverPower { state, at, .. } => {
                self.observe_receiver_power(state, at);
                vec![]
            }
            Event::ConsolePower { role, state, at } => self.observe_console(&role, state, at),
            Event::HaState {
                entity,
                state,
                attrs,
                changed,
                updated,
            } => self.handle_ha_state(entity, state, attrs, changed, updated, wall),
            Event::ConfigReloaded(config) => self.handle_config_reloaded(config, now),
            Event::Frame(frame) => self.handle_frame(frame, now, wall),
            Event::SendResult {
                to, data, status, ..
            } => {
                self.note_send_result(to, &data, status);
                vec![]
            }
            Event::Command(command) => self.handle_command(command, now),
            Event::Tick if self.bridge_online => self.bus.retry_identification(now),
            Event::Tick => vec![],
        };
        let command_stops = matches!(
            self.trigger,
            Some(DecisionTrigger::Command(
                Command::AllOff | Command::Standby(_)
            ))
        )
        .then(|| actions.clone());
        if was_warming && !self.warming {
            let event_trigger = self
                .trigger
                .replace(DecisionTrigger::Timer(TimerKind::Warmup));
            self.finish_warming(now, &mut actions);
            self.trigger = event_trigger;
        }
        if let Some(reason) = command_reason
            && !actions.is_empty()
            && self.decisions.is_empty()
        {
            self.record_command_actions(reason, command_stops.as_ref().unwrap_or(&actions).clone());
        }
        self.attach_command_stops(command_stops.as_deref().unwrap_or(&[]));
        actions.extend(self.resolve_startup_signal());
        actions.extend(self.expire_console_starts());
        self.discard_invalid_stream_path(now);
        actions.extend(self.timers(now, wall));
        self.note_sent_actions(&actions);
        self.evaluate_expectations(now);
        self.evaluate_drift(now, drift_input);
        actions
    }

    fn record_command_actions(&mut self, reason: &str, actions: Vec<Action>) {
        let id = self.record(None, None, None, reason, actions, None);
        for pending in &mut self.standby_verifications {
            let matches = match &self.trigger {
                Some(DecisionTrigger::Command(Command::AllOff)) => true,
                Some(DecisionTrigger::Command(Command::Standby(role))) => pending.role == *role,
                _ => false,
            };
            if matches && pending.parent.is_none() {
                pending.parent = Some(id);
            }
        }
    }

    fn note_sent_actions(&mut self, actions: &[Action]) {
        for action in actions {
            if let Action::CecSend { to, data } = action
                && let Some(pending) = self
                    .standby_verifications
                    .iter_mut()
                    .find(|pending| pending.la == *to && pending.frames.contains(&data.as_slice()))
            {
                pending.sent = pending.sent.saturating_add(1);
            }
        }
    }

    fn handle_tv_direct_unavailable(&mut self) {
        self.stream_path_tv.clear_direct();
        self.tv_direct = None;
        self.tv_last_usable = None;
        self.tv_run = None;
        self.tv_unreachable_streak = 0;
        self.tv_direct_unavailable = true;
        self.refresh_tv_sources();
    }

    fn observe_receiver_power(&mut self, state: DirectPower, at: DateTime<Utc>) {
        self.receiver_direct = Some((state, at));
        DirectRun::observe(&mut self.receiver_run, state, at);
        if state != DirectPower::Unreachable {
            Self::remember_direct(&mut self.receiver_last_usable, state, at);
        }
    }

    fn note_send_result(&mut self, to: u8, data: &[u8], status: SendStatus) {
        if let Some(pending) = self
            .standby_verifications
            .iter_mut()
            .find(|pending| pending.la == to && pending.frames.contains(&data))
        {
            match status {
                SendStatus::Ack => pending.acked = true,
                SendStatus::Nack => pending.nacked = pending.nacked.saturating_add(1),
                _ => {}
            }
        }
    }

    fn handle_bridge_online(&mut self, now: Instant) -> Vec<Action> {
        self.bridge_online = true;
        self.resync(now)
    }

    fn handle_bridge_offline(&mut self) -> Vec<Action> {
        self.bridge_online = false;
        self.stream_path = None;
        self.cancel_cec_expectations();
        self.standby_verifications.clear();
        vec![]
    }

    fn handle_ha_state(
        &mut self,
        entity: String,
        state: String,
        attrs: BTreeMap<String, Value>,
        changed: Option<DateTime<Utc>>,
        updated: Option<DateTime<Utc>>,
        wall: DateTime<Utc>,
    ) -> Vec<Action> {
        let previous = self.ha.get(&entity);
        let changed = changed.or_else(|| match previous {
            Some(previous) if previous.state == state => previous.changed,
            _ => Some(wall),
        });
        if entity == self.config.tv.entity {
            self.stream_path_tv.observe_ha(changed, wall, self.now);
        }
        self.ha.insert(
            entity,
            HaState {
                state,
                attrs,
                changed,
                updated: Some(updated.unwrap_or(wall)),
            },
        );
        vec![]
    }

    fn observe_tv_power(&mut self, state: DirectPower, at: DateTime<Utc>) {
        self.stream_path_tv.observe_direct(state, at, self.now);
        self.tv_direct = Some((state, at));
        DirectRun::observe(&mut self.tv_run, state, at);
        self.tv_unreachable_streak = if state == DirectPower::Unreachable {
            self.tv_unreachable_streak.saturating_add(1)
        } else {
            0
        };
        if state != DirectPower::Unreachable || self.tv_unreachable_streak >= 2 {
            Self::remember_direct(&mut self.tv_last_usable, state, at);
        }
    }

    fn remember_direct(
        cache: &mut Option<(DirectPower, DateTime<Utc>)>,
        state: DirectPower,
        at: DateTime<Utc>,
    ) {
        if cache.is_none_or(|(_, previous)| at >= previous) {
            *cache = Some((state, at));
        }
    }

    fn handle_config_reloaded(&mut self, config: Arc<Config>, now: Instant) -> Vec<Action> {
        self.stream_path = None;
        self.release_unconfirmed_starts();
        self.cancel_reconfigured_expectations(&config);
        let bridge_changed = self.config.bridge != config.bridge;
        let previous_config = std::mem::replace(&mut self.config, config);
        self.stream_path_tv.clear_direct();
        if self.config.tv.entity != previous_config.tv.entity {
            self.stream_path_tv.clear_ha();
        }
        self.intent.receiver_source = None;
        self.tv_direct = None;
        self.receiver_direct = None;
        self.startup_held.clear();
        self.resync_at = None;
        self.tv_last_usable = None;
        self.receiver_last_usable = None;
        self.tv_run = None;
        self.receiver_run = None;
        self.tv_direct_unavailable = false;
        self.tv_unreachable_streak = 0;
        self.refresh_tv_sources();
        for track in &mut self.drift_tracks {
            track.since = None;
        }
        self.standby_verifications.clear();
        self.reload_roles(&previous_config, now);
        if bridge_changed {
            self.bus = BusModel::new(
                self.config.bridge.logical_address(),
                self.config.timing.identify_retry_s,
                Self::required_queries(&self.config),
            );
            self.signals.clear();
            self.intent.active_role = None;
            for role in self.roles.values_mut() {
                role.power = RolePower::Off;
                role.last_event = None;
                role.poll_at = None;
            }
        } else {
            self.bus.configure_identification(
                self.config.timing.identify_retry_s,
                Self::required_queries(&self.config),
            );
        }
        let previous = std::mem::replace(
            &mut self.identity,
            identity::resolve(&self.config.device, &self.bus),
        );
        if !bridge_changed {
            self.discard_remapped_signals(previous);
        }
        self.warming = true;
        self.warm_until = now + Duration::from_secs(3);
        vec![]
    }

    fn reload_roles(&mut self, previous_config: &Config, now: Instant) {
        self.roles
            .retain(|role, _| self.config.device.iter().any(|d| &d.role == role));
        for device in &self.config.device {
            let role = self.roles.entry(device.role.clone()).or_default();
            role.direct = None;
            role.probe_sent_at = None;
            let previous_probe = previous_config
                .device
                .iter()
                .find(|old| old.role == device.role)
                .and_then(|old| old.probe.as_ref());
            if previous_probe != device.probe.as_ref() {
                role.probe_run = None;
                role.start_baseline = None;
            }
            role.start = None;
            role.start_first = None;
            role.poll_at = (role.power == RolePower::On && device.presence == Presence::Poll)
                .then_some(now + Duration::from_secs(self.config.timing.presence_poll_s));
            role.awaiting = false;
            role.misses = 0;
        }
    }

    fn discard_remapped_signals(&mut self, previous: Resolution) {
        for (role, old) in previous.roles {
            if self.identity.roles.get(&role) != Some(&old) {
                self.signals.remove(&old);
            }
        }
    }

    fn handle_frame(&mut self, frame: Frame, now: Instant, wall: DateTime<Utc>) -> Vec<Action> {
        if frame.from == self.bus.bridge {
            return vec![];
        }
        let mut previous_roles = self.identity.roles.clone();
        let keep_running = previous_roles
            .iter()
            .any(|(role, &la)| la == frame.from && self.roles[role].power == RolePower::On);
        let change = self.bus.identity_change(&frame, keep_running);
        let moved_from = self.bus.address_move_from(&frame);
        let changes = self.capture_identity_changes(&frame, change, moved_from);
        if let Some(previous_la) = self.prepare_address_change(&frame, change, moved_from) {
            // A continuous role binding must not replay its historical wake signals.
            for la in previous_roles.values_mut() {
                if *la == previous_la {
                    *la = frame.from;
                }
            }
        }
        let mut actions = self.learn_frame(&frame, now, wall, keep_running);
        self.record_identity_changes(changes, frame.from);
        self.reconcile_frame_roles(&previous_roles, &frame, now, &mut actions);
        actions.extend(self.fake_tv(&frame));
        self.forward_volume(&frame, &mut actions);
        actions
    }

    fn learn_frame(
        &mut self,
        frame: &Frame,
        now: Instant,
        wall: DateTime<Utc>,
        keep_running: bool,
    ) -> Vec<Action> {
        let actions = self.bus.handle(frame, now, wall, keep_running);
        self.signals
            .retain(|la, _| self.bus.entries.contains_key(la));
        if self.warming
            && frame.from != self.bus.bridge
            && matches!(
                frame.opcode,
                Some(
                    REPORT_POWER_STATUS
                        | REPORT_PHYSICAL_ADDRESS
                        | ACTIVE_SOURCE
                        | DEVICE_VENDOR_ID
                        | SET_OSD_NAME
                )
            )
        {
            self.warming = false;
        }
        self.refresh_identity();
        actions
    }

    fn prepare_address_change(
        &mut self,
        frame: &Frame,
        change: IdentityChange,
        moved_from: Option<u8>,
    ) -> Option<u8> {
        if change == IdentityChange::Replace || moved_from.is_some() {
            self.signals.remove(&frame.from);
        }
        if let Some(previous_la) = moved_from {
            self.standby_verifications
                .retain(|pending| pending.la != frame.from);
            if let Some(signals) = self.signals.remove(&previous_la) {
                self.signals.insert(frame.from, signals);
            }
            for pending in &mut self.standby_verifications {
                if pending.la == previous_la {
                    pending.la = frame.from;
                    // Results for sends to the old LA cannot classify the new target.
                    pending.sent = 0;
                    pending.acked = false;
                    pending.nacked = 0;
                }
            }
        }
        moved_from
    }

    fn refresh_identity(&mut self) {
        let resolution = identity::resolve(&self.config.device, &self.bus);
        let conflicts_changed = self.identity.conflicts != resolution.conflicts;
        self.identity = resolution;
        if conflicts_changed {
            self.record(
                None,
                None,
                None,
                if self.identity.conflicts.is_empty() {
                    "conflict_resolved"
                } else {
                    "conflict"
                },
                vec![],
                None,
            );
        }
        if self
            .settle
            .as_ref()
            .is_some_and(|(_, role, _, _)| self.identity.blocked.contains(role))
        {
            self.settle = None;
        }
    }

    fn reconcile_frame_roles(
        &mut self,
        previous_roles: &BTreeMap<String, u8>,
        frame: &Frame,
        now: Instant,
        actions: &mut Vec<Action>,
    ) {
        // Power-status replies verify an outgoing stop; they are not user wakes.
        // Do not buffer them either, since warming can replay buffered signals.
        if frame.opcode == Some(REPORT_POWER_STATUS)
            && self
                .standby_verifications
                .iter()
                .any(|pending| pending.la == frame.from)
        {
            return;
        }
        self.release_lost_roles(previous_roles, now, actions);
        let signal = self.signal(frame);
        self.observe_stream_path_frame(frame, signal, now);
        let signal = if self.hold_startup_signal(frame, signal) {
            None
        } else {
            signal
        };
        if let Some(signal) = signal {
            let signals = self.signals.entry(frame.from).or_default();
            signals.retain(|s| *s != signal);
            signals.push(signal);
        }
        let mappings: Vec<_> = self
            .identity
            .roles
            .iter()
            .map(|(r, &la)| (r.clone(), la))
            .collect();
        for (role, la) in mappings {
            if frame.from == la {
                let state = self.roles.get_mut(&role).expect("configured role");
                state.awaiting = false;
                state.misses = 0;
            }
            if let Some((signal, target)) =
                self.role_power_event(&role, la, previous_roles.get(&role).copied(), frame, signal)
            {
                actions.extend(self.apply_role_signal(&role, target, &format!("{signal:?}"), now));
            }
        }
    }

    fn release_lost_roles(
        &mut self,
        previous: &BTreeMap<String, u8>,
        now: Instant,
        actions: &mut Vec<Action>,
    ) {
        for role in previous.keys() {
            if !self.identity.roles.contains_key(role) && !self.identity.blocked.contains(role) {
                actions.extend(self.transition(role, RolePower::Off, "identity_lost", now));
            }
        }
    }

    fn role_power_event(
        &self,
        role: &str,
        la: u8,
        previous_la: Option<u8>,
        frame: &Frame,
        signal: Option<PowerEvent>,
    ) -> Option<(PowerEvent, RolePower)> {
        if previous_la != Some(la) {
            return self.buffered_power_event(role, la);
        }
        let device = self
            .config
            .device
            .iter()
            .find(|d| d.role == role)
            .expect("configured role");
        let signal = (la == frame.from).then_some(signal).flatten()?;
        let target = if device.on.contains(&signal) {
            RolePower::On
        } else if device.off.contains(&signal) {
            RolePower::Off
        } else {
            return None;
        };
        Some((signal, target))
    }

    fn buffered_power_event(&self, role: &str, la: u8) -> Option<(PowerEvent, RolePower)> {
        let device = self
            .config
            .device
            .iter()
            .find(|device| device.role == role)?;
        let signal = self
            .signals
            .get(&la)?
            .iter()
            .rev()
            .find(|signal| device.on.contains(signal) || device.off.contains(signal))?;
        Some((
            *signal,
            if device.on.contains(signal) {
                RolePower::On
            } else {
                RolePower::Off
            },
        ))
    }

    fn forward_volume(&mut self, frame: &Frame, actions: &mut Vec<Action>) {
        if frame.opcode != Some(USER_CONTROL_PRESSED)
            || ![self.bus.bridge, 5].contains(&frame.to)
            || !self.is_state(&self.config.sonos.entity, "playing")
        {
            return;
        }
        let Some((role, _)) = self
            .identity
            .roles
            .iter()
            .find(|(_, la)| **la == frame.from)
        else {
            return;
        };
        if !self.config.sonos.volume_from.contains(role) {
            return;
        }
        let action = match frame.params.first() {
            Some(0x41) => Action::ha("media_player", "volume_up", &self.config.sonos.entity),
            Some(0x42) => Action::ha("media_player", "volume_down", &self.config.sonos.entity),
            Some(0x43) => Action::ha("switch", "toggle", &self.config.sonos.mute_switch),
            _ => return,
        };
        self.record(
            Some(role.clone()),
            None,
            None,
            "sonos_volume",
            vec![action.clone()],
            None,
        );
        actions.push(action);
    }

    fn handle_command(&mut self, command: Command, now: Instant) -> Vec<Action> {
        let mut actions = vec![];
        match command {
            Command::SetMode(mode) => self.command_set_mode(mode),
            Command::Resync => self.command_resync(now, &mut actions),
            Command::Identify(la) => self.command_identify(la, now, &mut actions),
            Command::Forget(la) => self.command_forget(la, now, &mut actions),
            Command::SendRaw { to, data } => self.command_send_raw(to, data, &mut actions),
            Command::Takeover(role) => {
                actions.extend(self.transition(&role, RolePower::On, "manual_takeover", now));
            }
            Command::Show(role) => actions.extend(self.command_show(&role, now)),
            Command::Standby(role) => self.command_standby(&role, now, &mut actions),
            Command::AllOff => self.command_all_off(now, &mut actions),
        }
        actions
    }

    /// Shared by live admission and replay. No timers or decisions are advanced here.
    pub(crate) fn validate_show(&self, role: &str, now: Instant) -> Result<ShowOutcome, ShowError> {
        let state = self.roles.get(role).ok_or(ShowError::UnknownRole)?;
        if !self.bridge_online {
            return Err(ShowError::Unavailable);
        }
        let probe = self
            .config
            .device
            .iter()
            .find(|device| device.role == role)
            .and_then(|device| device.probe.as_ref())
            .ok_or(ShowError::Unsupported)?;
        if self.mode() == Mode::Shadow {
            return Err(ShowError::Shadow);
        }
        if self.warming
            || self.resync_running(now)
            || self.identity.blocked.contains(role)
            || !self
                .identity
                .roles
                .get(role)
                .and_then(|la| self.bus.entries.get(la))
                .is_some_and(|entry| entry.verified)
        {
            return Err(ShowError::NotReady);
        }
        state.require_awake_probe(now, Duration::from_secs(10.max(3 * probe.idle_poll_s())))?;
        if self.show_busy_until.is_some_and(|deadline| now < deadline) {
            return Err(ShowError::Busy);
        }
        let provisional_wake =
            probe.start_wake() == StartWake::Act && state.unconfirmed_start_wake();
        Ok(
            if state.power == RolePower::On
                && self.intent.active_role.as_deref() == Some(role)
                && !provisional_wake
            {
                ShowOutcome::Already
            } else {
                ShowOutcome::Taken
            },
        )
    }

    fn command_show(&mut self, role: &str, now: Instant) -> Vec<Action> {
        self.show_busy_until =
            Some(now + Duration::from_millis(self.config.timing.takeover_settle_ms));
        let keep_preset = self
            .settle
            .as_ref()
            .is_some_and(|(_, pending, preset, _)| pending == role && *preset);
        let actions = self.apply_role_transition(role, RolePower::On, "api_show", now, keep_preset);
        // Keep the start episode available for the decision's parent, then
        // discard it so neither expiry nor late arbitration can act on it.
        self.roles.get_mut(role).expect("configured role").start = None;
        let parent = self.settle.as_ref().expect("show schedules a settle").3;
        self.open_stream_path_claim(role, parent, now);
        actions
    }

    fn command_resync(&mut self, now: Instant, actions: &mut Vec<Action>) {
        if self.bridge_online && !self.resync_running(now) {
            actions.extend(self.resync(now));
            // Discarding held startup sources can already have recorded a row.
            self.record_command_actions("command_resync", actions.clone());
        }
    }

    fn command_set_mode(&mut self, mode: Mode) {
        if mode == Mode::Shadow {
            self.stream_path = None;
            self.stream_path_tv.clear_direct();
            self.release_unconfirmed_starts();
        }
        Arc::make_mut(&mut self.config).mode = mode;
        if mode == Mode::Shadow {
            self.close_drifts();
            self.cancel_expectations();
            self.standby_verifications.clear();
            for state in self.roles.values_mut() {
                state.start = None;
                state.start_baseline = None;
                state.start_first = None;
            }
        }
        self.record(None, None, None, "command_set_mode", vec![], None);
    }

    fn command_identify(&mut self, la: u8, now: Instant, actions: &mut Vec<Action>) {
        if la < 15 && la != self.bus.bridge {
            actions.extend(self.bus.manual_identify(la, now));
            // Accepted commands remain visible even when their send is queued.
            self.record(None, None, None, "command_identify", actions.clone(), None);
        }
    }

    fn command_forget(&mut self, la: u8, now: Instant, actions: &mut Vec<Action>) {
        if la < 15 && la != self.bus.bridge && self.bus.entries.remove(&la).is_some() {
            self.standby_verifications
                .retain(|pending| pending.la != la);
            self.signals.remove(&la);
            let previous_roles = self.identity.roles.clone();
            self.refresh_identity();
            for role in previous_roles.keys() {
                if !self.identity.roles.contains_key(role) && !self.identity.blocked.contains(role)
                {
                    actions.extend(self.transition(role, RolePower::Off, "identity_lost", now));
                }
            }
            let newly_bound: Vec<_> = self
                .identity
                .roles
                .iter()
                .filter(|(role, la)| previous_roles.get(*role) != Some(*la))
                .filter_map(|(role, &la)| {
                    self.buffered_power_event(role, la)
                        .map(|(signal, power)| (role.clone(), signal, power))
                })
                .collect();
            for (role, signal, power) in newly_bound {
                actions.extend(self.apply_role_signal(&role, power, &format!("{signal:?}"), now));
            }
            self.record(None, None, None, "command_forget", vec![], None);
        }
    }

    fn command_send_raw(&mut self, to: u8, data: Vec<u8>, actions: &mut Vec<Action>) {
        if to <= 15 && !data.is_empty() && data.len() <= self.config.bridge.max_raw_bytes() {
            actions.push(Action::CecSend { to, data });
        }
    }

    fn command_standby(&mut self, role: &str, now: Instant, actions: &mut Vec<Action>) {
        if !self.warming && !self.identity.blocked.contains(role) {
            actions.extend(self.stop_role(role, now));
            actions.extend(self.transition(role, RolePower::Off, "manual_standby", now));
        }
    }

    fn command_all_off(&mut self, now: Instant, actions: &mut Vec<Action>) {
        if !self.warming {
            for role in self.roles.keys().cloned().collect::<Vec<_>>() {
                actions.extend(self.stop_role(&role, now));
                actions.extend(self.transition(&role, RolePower::Off, "all_off", now));
            }
            self.off_at = Some(now + Duration::from_secs(self.config.timing.off_delay_s));
        }
    }

    fn command_reason(command: &Command) -> &'static str {
        match command {
            Command::AllOff => "command_all_off",
            Command::SetMode(_) => "command_set_mode",
            Command::Resync => "command_resync",
            Command::Identify(_) => "command_identify",
            Command::Forget(_) => "command_forget",
            Command::SendRaw { .. } => "command_send_raw",
            Command::Takeover(_) => "command_takeover",
            Command::Show(_) => "command_show",
            Command::Standby(_) => "command_standby",
        }
    }

    fn finish_warming(&mut self, now: Instant, actions: &mut Vec<Action>) {
        let pending: Vec<_> = self
            .identity
            .roles
            .iter()
            .filter_map(|(role, &la)| {
                self.buffered_power_event(role, la)
                    .map(|(_, power)| (role.clone(), power))
            })
            .collect();
        for (role, power) in pending {
            actions.extend(self.apply_role_signal(&role, power, "resync_complete", now));
        }
    }
    fn resync(&mut self, now: Instant) -> Vec<Action> {
        self.stream_path = None;
        self.discard_startup_holds();
        self.warming = true;
        self.resync_at = Some(now);
        self.startup_held.clear();
        self.startup_ignored = false;
        self.warm_until = now + Duration::from_secs(3);
        let unverified = self.bus.reset_identification(now);
        for role in self.roles.values_mut() {
            role.awaiting = false;
            role.misses = 0;
        }
        let mut actions = vec![Action::Resync];
        for la in unverified {
            actions.push(Action::Identify {
                la,
                queries: IdentifyQueries {
                    physical: true,
                    ..IdentifyQueries::default()
                },
            });
        }
        actions
    }
    fn signal(&self, frame: &Frame) -> Option<PowerEvent> {
        match frame.opcode {
            Some(IMAGE_VIEW_ON) if frame.to == self.bus.bridge => Some(PowerEvent::ImageViewOn),
            Some(TEXT_VIEW_ON) if frame.to == self.bus.bridge => Some(PowerEvent::TextViewOn),
            Some(ACTIVE_SOURCE) if frame.to == 15 && frame.params.len() == 2 => {
                Some(PowerEvent::ActiveSource)
            }
            Some(REPORT_PHYSICAL_ADDRESS) if frame.params.len() >= 3 => {
                Some(PowerEvent::ReportPhysicalAddress)
            }
            Some(STANDBY)
                if frame.from != self.bus.bridge && [self.bus.bridge, 15].contains(&frame.to) =>
            {
                Some(PowerEvent::Standby)
            }
            Some(INACTIVE_SOURCE) if frame.to == self.bus.bridge && frame.params.len() == 2 => {
                Some(PowerEvent::InactiveSource)
            }
            Some(REPORT_POWER_STATUS) => match frame.params.first() {
                Some(0) => Some(PowerEvent::PowerOn),
                Some(1) => Some(PowerEvent::PowerStandby),
                _ => None,
            },
            _ => None,
        }
    }
    fn transition(
        &mut self,
        role: &str,
        target: RolePower,
        reason: &str,
        now: Instant,
    ) -> Vec<Action> {
        if self.warming || self.identity.blocked.contains(role) || !self.roles.contains_key(role) {
            return vec![];
        }
        self.transition_role(role, target, reason, now)
    }

    /// Lifecycle release must also work during warm-up or identity conflicts.
    /// Ordinary control transitions enter through `transition` above.
    fn transition_role(
        &mut self,
        role: &str,
        target: RolePower,
        reason: &str,
        now: Instant,
    ) -> Vec<Action> {
        if self.roles[role].power == target {
            return vec![];
        }
        self.apply_role_transition(role, target, reason, now, false)
    }

    /// An explicit show can also take over for an On role that is inactive or
    /// was switched on by an unconfirmed early wake.
    fn apply_role_transition(
        &mut self,
        role: &str,
        target: RolePower,
        reason: &str,
        now: Instant,
        keep_preset: bool,
    ) -> Vec<Action> {
        let state = self.roles.get_mut(role).expect("configured role");
        let previous = state.power;
        state.power = target;
        if !self.warming
            && let Some(la) = self.identity.roles.get(role)
        {
            self.signals.remove(la);
        }
        if target == RolePower::On {
            state.on_since = Some(now);
        }
        state.last_event = Some(reason.into());
        state.misses = 0;
        state.awaiting = false;
        let poll = self
            .config
            .device
            .iter()
            .any(|d| d.role == role && d.presence == Presence::Poll);
        state.poll_at = (target == RolePower::On && poll)
            .then_some(now + Duration::from_secs(self.config.timing.presence_poll_s));
        let mut actions = vec![];
        let first_decision = self.decisions.len();
        let mut scheduled_settle = None;
        if target == RolePower::On {
            let preset = self.begin_wake(role, now, &mut actions) || keep_preset;
            scheduled_settle = Some((
                now + Duration::from_millis(self.config.timing.takeover_settle_ms),
                role.into(),
                preset,
            ));
        } else {
            self.schedule_room_off(role, now);
        }
        let id = self.record(
            Some(role.into()),
            Some(previous),
            Some(target),
            reason,
            actions.clone(),
            self.start_parent(role, target),
        );
        if let Some((deadline, role, preset)) = scheduled_settle {
            self.settle = Some((deadline, role, preset, id));
        }
        self.parent_transition_verifications(role, target, reason, first_decision, id);
        actions
    }

    fn begin_wake(&mut self, role: &str, now: Instant, actions: &mut Vec<Action>) -> bool {
        self.off_at = None;
        if self.intent.power == RoomPower::Off || !self.power_is_on(&self.config.tv.entity) {
            actions.push(Action::WakeTv);
        }
        self.stop_displaced_roles(role, now, actions);
        if self.is_state(&self.config.sonos.entity, "playing") {
            actions.push(Action::ha(
                "media_player",
                "media_stop",
                &self.config.sonos.entity,
            ));
        }
        let receiver_was_off =
            self.intent.power == RoomPower::Off || !self.power_is_on(&self.config.receiver.entity);
        if receiver_was_off {
            actions.push(Action::ha(
                "media_player",
                "turn_on",
                &self.config.receiver.entity,
            ));
        }
        let preset = receiver_was_off || self.intent.active_role.as_deref() != Some(role);
        self.intent.power = RoomPower::On;
        self.intent.active_role = Some(role.into());
        self.intent.receiver_source = self.config.receiver.select_source.then(|| {
            self.config
                .device
                .iter()
                .find(|device| device.role == role)
                .expect("configured role")
                .source
                .clone()
        });
        preset
    }
    fn stop_displaced_roles(&mut self, role: &str, now: Instant, actions: &mut Vec<Action>) {
        for other in self
            .roles
            .keys()
            .filter(|r| r.as_str() != role)
            .cloned()
            .collect::<Vec<_>>()
        {
            if self.roles[&other].power == RolePower::On {
                let stop = self.stop_role(&other, now);
                if !stop.is_empty() || self.roles[&other].unconfirmed_start_wake() {
                    self.mark_role_off(&other, "taken_over");
                    self.record(
                        Some(other.clone()),
                        Some(RolePower::On),
                        Some(RolePower::Off),
                        "taken_over",
                        vec![],
                        None,
                    );
                    actions.extend(stop);
                }
            }
        }
    }

    fn mark_role_off(&mut self, role: &str, reason: &str) -> RolePower {
        let state = self.roles.get_mut(role).expect("configured role");
        let previous = state.power;
        state.power = RolePower::Off;
        state.last_event = Some(reason.into());
        state.poll_at = None;
        state.awaiting = false;
        state.misses = 0;
        if let Some(la) = self.identity.roles.get(role) {
            self.signals.remove(la);
        }
        previous
    }

    fn schedule_room_off(&mut self, role: &str, now: Instant) {
        if self.intent.active_role.as_deref() == Some(role) {
            self.intent.active_role = None;
            self.settle = None;
        }
        self.off_at = Some(now + Duration::from_secs(self.config.timing.off_delay_s));
    }

    fn parent_transition_verifications(
        &mut self,
        role: &str,
        target: RolePower,
        reason: &str,
        first_decision: usize,
        id: u64,
    ) {
        for pending in &mut self.standby_verifications {
            let stopped_here = if target == RolePower::On {
                self.decisions[first_decision..self.decisions.len() - 1]
                    .iter()
                    .any(|decision| {
                        decision.reason == "taken_over"
                            && decision.role.as_deref() == Some(&pending.role)
                    })
            } else {
                matches!(reason, "all_off" | "manual_standby") && pending.role == role
            };
            if stopped_here && pending.parent.is_none() {
                pending.parent = Some(id);
            }
        }
    }

    fn stop_role(&mut self, role: &str, now: Instant) -> Vec<Action> {
        if self.identity.blocked.contains(role) {
            return vec![];
        }
        let Some(device) = self.config.device.iter().find(|d| d.role == role) else {
            return vec![];
        };
        let actions = match device.takeover {
            Takeover::CecStandby | Takeover::CecPauseStandby => {
                let Some(&la) = self.identity.roles.get(role) else {
                    return vec![];
                };
                self.standby_verifications
                    .retain(|pending| pending.la != la);
                let frames = Self::stop_frames(device.takeover);
                let actions = StandbyVerification::actions(la, frames);
                if self.config.mode == Mode::Active && device.verify_standby {
                    self.standby_verifications.push(StandbyVerification {
                        la,
                        role: role.into(),
                        frames,
                        deadline: now
                            + Duration::from_millis(self.config.timing.takeover_settle_ms),
                        attempts: 0,
                        sent: 0,
                        acked: false,
                        nacked: 0,
                        parent: None,
                    });
                }
                actions
            }
            Takeover::HaMediaStop => device
                .media_player
                .as_ref()
                .map(|entity| vec![Action::ha("media_player", "media_stop", entity)])
                .unwrap_or_default(),
            Takeover::None => vec![],
        };
        if !actions.is_empty() {
            self.stopped_roles.push(role.into());
        }
        actions
    }
    fn timers(&mut self, now: Instant, wall: DateTime<Utc>) -> Vec<Action> {
        if self.warming {
            return vec![];
        }
        self.trigger = Some(DecisionTrigger::Timer(TimerKind::RoomOff));
        let mut actions = self.expire_off_timer(now, wall);
        self.trigger = Some(DecisionTrigger::Timer(TimerKind::TakeoverSettle));
        actions.extend(self.expire_settle_timer(now, wall));
        self.trigger = Some(DecisionTrigger::Timer(TimerKind::Presence));
        self.poll_presence(now, &mut actions);
        self.trigger = Some(DecisionTrigger::Timer(TimerKind::StandbyVerification));
        self.verify_standby(now, &mut actions);
        self.retry_stream_path(now, &mut actions);
        actions
    }

    fn verify_standby(&mut self, now: Instant, actions: &mut Vec<Action>) {
        let mut index = 0;
        while index < self.standby_verifications.len() {
            let pending = &self.standby_verifications[index];
            if pending.deadline > now {
                index += 1;
                continue;
            }
            let cancelled = self.identity.blocked.contains(&pending.role)
                || self.identity.roles.get(&pending.role) != Some(&pending.la)
                || self
                    .roles
                    .get(&pending.role)
                    .is_some_and(|state| state.power == RolePower::On);
            let confirmed = self.bus.entries.get(&pending.la).is_some_and(|entry| {
                matches!(entry.power, BusPower::Standby | BusPower::Transition)
            });
            if cancelled || confirmed {
                let pending = self.standby_verifications.swap_remove(index);
                self.standby_result(
                    &pending,
                    if cancelled {
                        VerificationResult::Cancelled
                    } else {
                        VerificationResult::Confirmed
                    },
                );
            } else if pending.attempts < self.config.timing.standby_retries {
                let pending = &mut self.standby_verifications[index];
                pending.attempts += 1;
                pending.deadline =
                    now + Duration::from_millis(self.config.timing.takeover_settle_ms);
                actions.extend(StandbyVerification::actions(pending.la, pending.frames));
                if let Some(decision) = pending
                    .parent
                    .and_then(|id| self.pending_decisions.get_mut(&id))
                    && let Some(expectation) =
                        decision.expectations.iter_mut().find(|expectation| {
                            expectation.subject.strip_prefix("role:") == Some(&pending.role)
                        })
                {
                    expectation.attempts = pending.attempts;
                }
                index += 1;
            } else {
                let pending = self.standby_verifications.swap_remove(index);
                self.standby_result(&pending, VerificationResult::Exhausted);
            }
        }
    }

    fn expire_off_timer(&mut self, now: Instant, wall: DateTime<Utc>) -> Vec<Action> {
        if !self.off_at.is_some_and(|deadline| deadline <= now) {
            return vec![];
        }
        self.off_at = None;
        if !self.room_can_turn_off() {
            return vec![];
        }
        let actions = vec![
            Action::TvOff,
            Action::ha("media_player", "turn_off", &self.config.receiver.entity),
        ];
        self.intent = RoomIntent::off(wall);
        self.record(None, None, None, "off_timer_expired", actions.clone(), None);
        actions
    }

    fn expire_settle_timer(&mut self, now: Instant, wall: DateTime<Utc>) -> Vec<Action> {
        if !self.settle.as_ref().is_some_and(|settle| settle.0 <= now) {
            return vec![];
        }
        let (_, role, preset, parent) = self.settle.take().expect("due settle");
        if !self
            .roles
            .get(&role)
            .is_some_and(|state| state.power == RolePower::On)
        {
            return vec![];
        }
        let device = self
            .config
            .device
            .iter()
            .find(|device| device.role == role)
            .expect("configured role");
        let mut actions = vec![];
        if self.config.receiver.select_source
            && self
                .ha
                .get(&self.config.receiver.entity)
                .and_then(|state| state.attrs.get("source"))
                .and_then(Value::as_str)
                != Some(&device.source)
        {
            actions.push(Action::HaCall {
                domain: "media_player".into(),
                service: "select_source".into(),
                entity: self.config.receiver.entity.clone(),
                data: json!({"source": device.source}),
            });
        }
        if preset && let Some(script) = self.preset(wall) {
            actions.push(Action::ha("script", "turn_on", script));
        }
        actions.extend(self.settle_stream_path(now));
        self.record(
            Some(role),
            None,
            None,
            "takeover_settled",
            actions.clone(),
            Some(parent),
        );
        actions
    }

    fn clear_cec_power(&mut self, la: u8) {
        self.signals.remove(&la);
        if let Some(entry) = self.bus.entries.get_mut(&la) {
            entry.power = BusPower::Unknown;
            entry.power_at = None;
        }
    }

    fn poll_presence(&mut self, now: Instant, actions: &mut Vec<Action>) {
        for role in self.roles.keys().cloned().collect::<Vec<_>>() {
            if self.identity.blocked.contains(&role) {
                continue;
            }
            if !self.roles[&role]
                .poll_at
                .is_some_and(|deadline| deadline <= now)
            {
                continue;
            }
            let Some(&la) = self.identity.roles.get(&role) else {
                self.roles.get_mut(&role).expect("role").poll_at = None;
                continue;
            };
            let state = self.roles.get_mut(&role).expect("role");
            if !self.bridge_online {
                state.poll_at = Some(now + Duration::from_secs(self.config.timing.presence_poll_s));
                continue;
            }
            if state.awaiting {
                state.misses += 1;
            }
            if state.misses >= self.config.timing.presence_misses {
                self.clear_cec_power(la);
                actions.extend(self.transition(&role, RolePower::Off, "presence_timeout", now));
            } else {
                state.awaiting = true;
                state.poll_at = Some(now + Duration::from_secs(self.config.timing.presence_poll_s));
                actions.push(Action::PresencePoll { la });
            }
        }
    }
    fn preset(&self, wall: DateTime<Utc>) -> Option<&str> {
        let tz: chrono_tz::Tz = self.config.presets.timezone.parse().ok()?;
        let time = wall.with_timezone(&tz);
        let minute = time.hour() * 60 + time.minute();
        let parse = |s: &str| -> u32 {
            let (h, m) = s.split_once(':').expect("validated time");
            h.parse::<u32>().expect("hour") * 60 + m.parse::<u32>().expect("minute")
        };
        self.config
            .presets
            .slot
            .iter()
            .find(|s| minute >= parse(&s.from) && minute < parse(&s.to))
            .map(|s| s.script.as_str())
    }
    fn is_state(&self, entity: &str, state: &str) -> bool {
        self.ha.get(entity).is_some_and(|s| s.state == state)
    }
    fn power_is_on(&self, entity: &str) -> bool {
        self.ha.get(entity).is_some_and(|cached| {
            cached.state == "on" && self.power_run_after_room_off(cached.changed)
        })
    }

    fn power_run_after_room_off(&self, started: Option<DateTime<Utc>>) -> bool {
        self.intent
            .off_at
            .is_none_or(|off_at| started.is_some_and(|at| at > off_at))
    }
    fn fake_tv(&self, frame: &Frame) -> Vec<Action> {
        if frame.from == self.bus.bridge || frame.from >= 15 {
            return vec![];
        }
        let data = if self.config.fake_tv.replies && frame.to == self.bus.bridge {
            match frame.opcode {
                Some(GIVE_DEVICE_POWER_STATUS) => Some(vec![REPORT_POWER_STATUS, 0]),
                Some(GET_CEC_VERSION) => Some(vec![CEC_VERSION, 5]),
                Some(GIVE_OSD_NAME) => Some(
                    std::iter::once(SET_OSD_NAME)
                        .chain(self.config.fake_tv.osd_name.bytes())
                        .collect(),
                ),
                Some(GET_MENU_LANGUAGE) => Some(vec![SET_MENU_LANGUAGE, b'e', b'n', b'g']),
                _ => None,
            }
        } else {
            None
        };
        if let Some(data) = data {
            return vec![Action::CecSend {
                to: frame.from,
                data,
            }];
        }
        vec![]
    }

    /// The open set is live reporting state, never restored from the decision ring.
    pub fn drift(&self) -> Vec<DriftDetail> {
        self.drift_tracks
            .iter()
            .filter_map(|track| track.open.clone())
            .collect()
    }

    fn drift_deadlines(&self) -> impl Iterator<Item = Instant> + '_ {
        self.drift_tracks
            .iter()
            .filter_map(|track| track.since)
            .map(|(since, _)| since + Duration::from_secs(self.config.verify.drift_grace_s))
    }

    fn drift_intended(&self, subject: &str, field: Field) -> Option<&str> {
        let entity = match subject {
            "tv" => &self.config.tv.entity,
            _ => &self.config.receiver.entity,
        };
        if entity.is_empty() {
            return None;
        }
        match (field, self.intent.power) {
            (Field::Power, RoomPower::On) => Some("on"),
            (Field::Power, RoomPower::Off) => Some("off"),
            (Field::Source, RoomPower::On) => self.intent.receiver_source.as_deref(),
            _ => None,
        }
    }

    fn evaluate_drift(&mut self, now: Instant, input: DriftInput) {
        if self.mode() == Mode::Shadow {
            self.close_drifts();
            return;
        }
        if self.warming {
            return;
        }
        for index in 0..DRIFT_FIELDS.len() {
            let mut track = std::mem::take(&mut self.drift_tracks[index]);
            self.evaluate_drift_field(&mut track, index, now, input);
            self.drift_tracks[index] = track;
        }
    }

    fn evaluate_drift_field(
        &mut self,
        track: &mut DriftTrack,
        index: usize,
        now: Instant,
        input: DriftInput,
    ) {
        let (subject, field) = DRIFT_FIELDS[index];
        let intended = self.drift_intended(subject, field);
        if track.intended.as_deref() != intended {
            track.since = None;
            track.intended = intended.map(str::to_owned);
            self.close_drift_field(track, index, true);
        }
        let Some(intended) = self.drift_intended(subject, field) else {
            track.since = None;
            return;
        };
        let sample = self.newest_independent_sample(
            subject,
            field,
            self.drift_sources(subject, field),
            None,
        );
        let Some(sample) = sample else {
            track.since = None;
            return;
        };
        let (via, observed, at) = sample;
        if self.drift_field_pending(subject, field) {
            track.since = None;
            return;
        }
        if expectations::sample_agrees(via, observed, intended) {
            track.since = None;
            if track.newer_than_onset(at) {
                self.close_drift_field(track, index, false);
            }
        } else if let Some((detail, trigger)) =
            self.drift_onset(track, index, now, input, (intended, sample))
        {
            track.open = Some(detail.clone());
            track.since = None;
            self.record_drift("drift", detail, trigger);
        }
    }

    fn drift_onset(
        &self,
        track: &mut DriftTrack,
        index: usize,
        now: Instant,
        input: DriftInput,
        comparison: (&str, (Via, &str, DateTime<Utc>)),
    ) -> Option<(DriftDetail, DecisionTrigger)> {
        if track.open.is_some() {
            return None;
        }
        let (subject, field) = DRIFT_FIELDS[index];
        let (intended, (via, observed, at)) = comparison;
        let (since, since_wall) = track.disagreement_since(now, self.wall, at, observed);
        if now.duration_since(since) < Duration::from_secs(self.config.verify.drift_grace_s) {
            return None;
        }
        let detail = DriftDetail {
            subject: subject.into(),
            field,
            intended: intended.into(),
            observed: observed.into(),
            via,
            since: since_wall,
        };
        let trigger = if input.is_sample(subject, via) {
            DecisionTrigger::Observation(via)
        } else {
            DecisionTrigger::Timer(TimerKind::DriftGrace)
        };
        Some((detail, trigger))
    }

    fn drift_sources(&self, subject: &str, field: Field) -> &[Via] {
        match (subject, field) {
            ("tv", _) => expectations::tv_sources(&self.config, !self.tv_direct_unavailable),
            ("receiver", Field::Power) => expectations::receiver_power_sources(&self.config),
            _ => &[Via::Ha],
        }
    }

    fn close_drift_field(&mut self, track: &mut DriftTrack, index: usize, intent_change: bool) {
        if track.open.is_none() {
            return;
        }
        let (subject, field) = DRIFT_FIELDS[index];
        let sample = if intent_change {
            self.drift_closure_sample(subject, field, self.drift_sources(subject, field))
        } else {
            self.newest_independent_sample(subject, field, self.drift_sources(subject, field), None)
        };
        let observed = sample.map(|(via, value, _)| (via, value));
        if let Some(detail) = Self::resolved_drift(track, observed) {
            let via = detail.via;
            self.record_drift("drift_resolved", detail, DecisionTrigger::Observation(via));
        }
    }

    fn close_drifts(&mut self) {
        for index in 0..DRIFT_FIELDS.len() {
            let mut track = std::mem::take(&mut self.drift_tracks[index]);
            track.since = None;
            self.close_drift_field(&mut track, index, false);
            self.drift_tracks[index] = track;
        }
    }

    fn drift_field_pending(&self, subject: &str, field: Field) -> bool {
        if subject == "receiver" && field == Field::Source && self.settle.is_some() {
            return true;
        }
        self.field_expectation_pending(subject, field)
    }

    fn field_expectation_pending(&self, subject: &str, field: Field) -> bool {
        self.pending_decisions.values().any(|pending| {
            pending.expectations.iter().any(|expectation| {
                expectation.outcome == Outcome::Pending
                    && expectation.subject == subject
                    && expectation.field == field
            })
        })
    }

    fn resolved_drift(
        track: &mut DriftTrack,
        observed: Option<(Via, &str)>,
    ) -> Option<DriftDetail> {
        let mut detail = track.open.take()?;
        let (via, value) = observed.unwrap_or((detail.via, "unknown"));
        detail.observed = value.into();
        detail.via = via;
        Some(detail)
    }

    fn record_drift(&mut self, reason: &str, detail: DriftDetail, trigger: DecisionTrigger) {
        let previous = self.trigger.replace(trigger);
        self.record(None, None, None, reason, vec![], None);
        self.decisions.last_mut().expect("recorded drift").drift = Some(detail);
        self.trigger = previous;
    }

    fn record(
        &mut self,
        role: Option<String>,
        from: Option<RolePower>,
        to: Option<RolePower>,
        reason: &str,
        actions: Vec<Action>,
        parent: Option<u64>,
    ) -> u64 {
        if to == Some(RolePower::On)
            && let Some(role) = role.as_deref()
        {
            self.cancel_woken_role_expectations(role);
        }
        let id = self.next_decision_id;
        self.next_decision_id = id.checked_add(1).expect("decision id exhausted");
        let mut expectations = self.decision_expectations(role.as_deref(), to, reason, &actions);
        let contested = self.prepare_expectations(&mut expectations);
        let verdict = expectations::verdict(&expectations);
        if verdict == Verdict::Pending {
            self.pending_decisions.insert(
                id,
                PendingDecision::new(self.now, self.wall, expectations.clone(), |expectation| {
                    contested.iter().any(|(subject, field)| {
                        subject == &expectation.subject && *field == expectation.field
                    })
                }),
            );
        }
        self.decisions.push(Decision {
            id,
            parent,
            trigger: self.trigger.as_ref().expect("decision trigger").recorded(),
            role,
            from,
            to,
            reason: reason.into(),
            actions,
            would: false,
            expectations,
            verdict,
            drift: None,
            identity: None,
        });
        id
    }
    pub fn mode(&self) -> Mode {
        self.config.mode
    }
}
