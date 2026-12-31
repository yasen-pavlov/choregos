pub mod bridge;
pub mod cli;
pub mod denon;
pub mod executor;
pub mod ha;
pub mod mqtt;
pub mod observe;
mod press;
pub mod probe;
pub mod trace;
pub mod webos;
pub mod wol;

use crate::{
    action::Action,
    cec::{Frame, bus::LearnedIdentity, frame::physical_address, keys::RemoteKey, opcode},
    config::{Config, ConfigError},
    engine::{Engine, Event},
    state::{
        AppState, BridgeTelemetry, BusEntryView, Command, CommandError, ConsoleState, DecisionView,
        FrameDirection, FrameView, HaEntityView, HaView, Mode, PressError, PressResult, RolePower,
        RoleView, ShowError, ShowOutcome, ShowResult, Snapshot, UiEvent,
    },
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot, watch};

pub(crate) enum Request {
    Command(Command, Option<oneshot::Sender<Result<(), CommandError>>>),
    PressKey {
        key: RemoteKey,
        role: Option<String>,
        reply: oneshot::Sender<Result<PressResult, PressError>>,
    },
    Show {
        role: String,
        deadline: tokio::time::Instant,
        reply: ShowReply,
    },
    /// The configuration file as it is on disk now.
    ReadConfig(oneshot::Sender<Result<String, ConfigError>>),
    /// Writes the text when the file's `config_hash` still equals the expected hash.
    SaveConfig(String, u64, oneshot::Sender<Result<(), ConfigError>>),
}
pub(crate) struct ShowReply {
    pub(crate) accepted: oneshot::Sender<()>,
    pub(crate) result: oneshot::Sender<Result<ShowResult, ShowError>>,
}

pub(crate) enum Input {
    Event(Event),
    BridgeTelemetry(BridgeTelemetry),
    Bridge {
        entry: trace::TraceEntry,
        decoded: bridge::Decoded,
    },
    Connection {
        mqtt: bool,
        connected: bool,
    },
    Request(Request),
}

struct Adapters {
    executor: Arc<executor::Executor>,
    mqtt_task: tokio::task::JoinHandle<()>,
    ha_task: tokio::task::JoinHandle<()>,
    effects: mpsc::Sender<(Arc<Config>, Vec<Action>)>,
    worker: tokio::task::JoinHandle<()>,
    observer: Arc<observe::Observer>,
}
impl Adapters {
    fn start(config: &Config, tx: mpsc::Sender<Input>, removed_roles: &[String]) -> Self {
        let (mqtt, mqtt_task) = mqtt::Mqtt::start(config, tx.clone(), removed_roles);
        let (ha, ha_task) = ha::Ha::start(config, tx.clone());
        let executor = Arc::new(executor::Executor {
            mqtt,
            ha,
            active: Arc::new(AtomicBool::new(config.mode == Mode::Active)),
        });
        let observer = Arc::new(observe::Observer::new(tx, executor.active.clone()));
        observer.start(Arc::new(config.clone()));
        let worker_observer = observer.clone();
        let (effects, rx) = mpsc::channel::<(Arc<Config>, Vec<Action>)>(64);
        let worker = tokio::spawn(ordered_effects(executor.clone(), worker_observer, rx));
        Self {
            executor,
            mqtt_task,
            ha_task,
            effects,
            worker,
            observer,
        }
    }
    fn dispatch(&self, actions: Vec<Action>, engine: &Engine) -> Vec<(Frame, Option<String>)> {
        let known_las: Vec<_> = engine.identity.roles.values().copied().collect();
        let mut ordered = vec![];
        let mut sent = vec![];
        for action in actions {
            if let Some(frames) = self.executor.fast_lane(&action, &engine.config, &known_las) {
                sent.extend(frames);
            } else {
                ordered.push(action);
            }
        }
        for device in engine
            .config
            .device
            .iter()
            .filter(|device| device.probe.is_some())
        {
            let wake = engine.decisions.iter().any(|decision| {
                !decision.would
                    && decision.role.as_deref() == Some(&device.role)
                    && decision.to == Some(RolePower::On)
            });
            let stopped = engine.identity.roles.get(&device.role).is_some_and(|la| {
                sent.iter()
                    .any(|(frame, _)| frame.to == *la && frame.opcode == Some(opcode::STANDBY))
            });
            if wake || stopped {
                self.observer.console(
                    engine.config.clone(),
                    &device.role,
                    if wake {
                        ConsoleState::Awake
                    } else {
                        ConsoleState::Standby
                    },
                );
            }
        }
        if !ordered.is_empty()
            && self
                .effects
                .try_send((engine.config.clone(), ordered))
                .is_err()
        {
            tracing::warn!("dropping ordered effects: worker queue full or stopped");
        }
        sent
    }
    async fn stop(self) {
        drop(self.effects);
        let mut worker = self.worker;
        if tokio::time::timeout(Duration::from_secs(3), &mut worker)
            .await
            .is_err()
        {
            tracing::warn!("ordered worker drain timed out; cancelling remaining effects");
            worker.abort();
        }
        self.observer.stop();
        self.executor.mqtt.shutdown();
        tokio::time::sleep(Duration::from_millis(100)).await;
        self.ha_task.abort();
        self.mqtt_task.abort();
    }
}

async fn ordered_effects(
    executor: Arc<executor::Executor>,
    observer: Arc<observe::Observer>,
    mut rx: mpsc::Receiver<(Arc<Config>, Vec<Action>)>,
) {
    while let Some((config, actions)) = rx.recv().await {
        for action in actions {
            if let Err(error) = executor.execute(&action, &config).await {
                tracing::error!(error = %error, "action failed");
            }
            match action {
                Action::WakeTv | Action::TvOff => observer.tv(config.clone()),
                Action::HaCall {
                    entity, service, ..
                } if entity == config.receiver.entity => match service.as_str() {
                    "turn_on" | "turn_off" => observer.receiver(config.clone(), true),
                    _ => {}
                },
                _ => {}
            }
        }
    }
}

const IDENTITY_LIFETIME_DAYS: i64 = 30;

#[derive(Deserialize, Serialize)]
struct PersistedState {
    version: u32,
    next_decision_id: u64,
    identities: Vec<LearnedIdentity>,
    decisions: Vec<DecisionView>,
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            version: 2,
            next_decision_id: 1,
            identities: vec![],
            decisions: vec![],
        }
    }
}

impl PersistedState {
    async fn load(path: &Path, wall: DateTime<Utc>) -> Option<Self> {
        let bytes = match tokio::fs::read(path).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                tracing::warn!(error = %error, "cannot read persisted state; starting empty");
                return None;
            }
        };
        let decoded = (|| -> anyhow::Result<(Self, bool)> {
            let mut value: serde_json::Value = serde_json::from_slice(&bytes)?;
            let migrated = match value["version"].as_u64() {
                Some(1) => true,
                Some(2) => false,
                _ => {
                    tracing::warn!("unknown persisted state version; starting empty");
                    return Ok((Self::default(), false));
                }
            };
            if migrated {
                let decisions = value["decisions"]
                    .as_array_mut()
                    .ok_or_else(|| anyhow::anyhow!("missing decision ring"))?;
                for (index, decision) in decisions.iter_mut().enumerate() {
                    decision["id"] = serde_json::json!(index as u64 + 1);
                    decision["parent"] = serde_json::Value::Null;
                    decision["trigger"] = serde_json::json!({"kind":"service","name":"migrated"});
                }
                let next = decisions.len() as u64 + 1;
                value["next_decision_id"] = serde_json::json!(next);
                value["version"] = serde_json::json!(2);
            }
            let mut state: Self = serde_json::from_value(value)?;
            let after_ring = state
                .decisions
                .iter()
                .map(|row| row.id)
                .max()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("decision ring exhausted"))?;
            state.next_decision_id = state.next_decision_id.max(after_ring);
            anyhow::ensure!(
                state.next_decision_id < u64::MAX / 2,
                "decision counter exhausted"
            );
            Ok((state, migrated))
        })();
        match decoded {
            Ok((mut state, migrated)) => {
                state.identities.retain(|identity| {
                    wall.signed_duration_since(identity.confirmed_at)
                        <= chrono::Duration::days(IDENTITY_LIFETIME_DAYS)
                });
                if migrated {
                    match serde_json::to_vec(&state) {
                        Ok(bytes) => {
                            if let Err(error) = persist_bytes(path, &bytes).await {
                                tracing::warn!(%error, "cannot persist migrated state; continuing");
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "cannot encode migrated state; continuing")
                        }
                    }
                }
                Some(state)
            }
            Err(error) => {
                tracing::warn!(error = %error, "corrupt persisted state; starting empty");
                None
            }
        }
    }

    fn identities_match(identities: &[LearnedIdentity], engine: &Engine) -> bool {
        let mut current = engine.bus.entries.iter().filter(|(la, entry)| {
            **la != engine.bus.bridge
                && entry.confirmed_at.is_some()
                && (entry.physical.is_some() || entry.vendor.is_some() || entry.osd.is_some())
        });
        identities.iter().all(|saved| {
            current.next().is_some_and(|(&la, entry)| {
                saved.la == la
                    && saved.physical == entry.physical
                    && saved.vendor == entry.vendor
                    && saved.osd == entry.osd
                    && saved.device_type == entry.device_type
                    && Some(saved.confirmed_at) == entry.confirmed_at
            })
        }) && current.next().is_none()
    }

    fn capture(engine: &Engine, decisions: &VecDeque<DecisionView>) -> Self {
        Self {
            version: 2,
            next_decision_id: engine.next_decision_id,
            identities: engine
                .bus
                .entries
                .iter()
                .filter(|(la, entry)| {
                    **la != engine.bus.bridge
                        && entry.confirmed_at.is_some()
                        && (entry.physical.is_some()
                            || entry.vendor.is_some()
                            || entry.osd.is_some())
                })
                .map(|(&la, entry)| LearnedIdentity {
                    la,
                    physical: entry.physical,
                    vendor: entry.vendor,
                    osd: entry.osd.clone(),
                    device_type: entry.device_type,
                    confirmed_at: entry.confirmed_at.expect("filtered confirmation time"),
                })
                .collect(),
            decisions: decisions.iter().cloned().collect(),
        }
    }
}

const STATE_WRITE_RETRY: Duration = Duration::from_secs(60);

struct StateWriter {
    updates: watch::Sender<Option<Arc<Vec<u8>>>>,
    task: tokio::task::JoinHandle<()>,
}

impl StateWriter {
    fn start(path: PathBuf) -> Self {
        let (updates, mut receiver) = watch::channel::<Option<Arc<Vec<u8>>>>(None);
        let task = tokio::spawn(async move {
            let mut pending = None;
            let mut retry_at = None;
            let mut failed = false;
            let mut closing = false;
            loop {
                if pending.is_none() {
                    if receiver.changed().await.is_err() {
                        break;
                    }
                    pending = receiver.borrow_and_update().clone();
                }
                if let Some(deadline) = retry_at.take() {
                    tokio::select! {
                        result = receiver.changed(), if !closing => {
                            if result.is_ok() {
                                pending = receiver.borrow_and_update().clone();
                            } else {
                                // Shutdown: make the final attempt now rather than after the backoff.
                                closing = true;
                            }
                        }
                        _ = tokio::time::sleep_until(deadline) => {}
                    }
                }
                let Some(bytes) = pending.as_ref() else {
                    continue;
                };
                match persist_bytes(&path, bytes).await {
                    Ok(()) => {
                        if failed {
                            tracing::info!("state persistence recovered");
                        }
                        failed = false;
                        pending = None;
                        if closing {
                            break;
                        }
                    }
                    Err(error) => {
                        if !failed {
                            tracing::warn!(error = %error, "cannot persist state; retrying after 60 seconds or on new state");
                        }
                        failed = true;
                        if closing {
                            break;
                        }
                        retry_at = Some(tokio::time::Instant::now() + STATE_WRITE_RETRY);
                    }
                }
            }
        });
        Self { updates, task }
    }

    fn submit(&self, bytes: Vec<u8>) {
        self.updates.send_replace(Some(Arc::new(bytes)));
    }

    async fn flush(self) {
        drop(self.updates);
        if let Err(error) = self.task.await {
            tracing::warn!(error = %error, "state writer stopped unexpectedly");
        }
    }
}

struct Runtime {
    state: AppState,
    path: PathBuf,
    tx: mpsc::Sender<Input>,
    engine: Engine,
    adapters: Option<Adapters>,
    snapshot: Snapshot,
    last_states: String,
    removed_roles: BTreeSet<String>,
    writer: Option<StateWriter>,
    trace: Option<trace::TraceWriter>,
    last_identities: Option<Vec<LearnedIdentity>>,
    decisions_dirty: bool,
    press: Option<press::InFlight>,
}

impl Runtime {
    async fn new(
        state: AppState,
        path: PathBuf,
        tx: mpsc::Sender<Input>,
        config: Config,
        adapters: Adapters,
    ) -> Self {
        let now = Instant::now();
        let wall = Utc::now();
        let state_path = path.with_file_name("choregos.state.json");
        let restored = PersistedState::load(&state_path, wall)
            .await
            .unwrap_or_default();
        let mut engine = Engine::new(config, now, restored.identities, restored.next_decision_id);
        engine.handle(Event::ServiceStarted, now, wall);
        let mut snapshot = state.snapshot();
        snapshot.decisions = restored.decisions.into_iter().rev().take(2000).collect();
        snapshot.decisions.make_contiguous().reverse();
        for decision in &snapshot.decisions {
            if decision.verdict == crate::action::Verdict::Pending {
                engine.cancel_interrupted(decision.id, decision.expectations.clone());
            }
        }
        // Startup uses the same engine id allocation and publication path as all decisions.
        let trace = trace::TraceWriter::start(
            state_directory(&state_path).to_path_buf(),
            engine.config.trace.keep_days,
            wall,
            PersistedState::capture(&engine, &snapshot.decisions).identities,
        );
        let mut runtime = Self {
            snapshot,
            state,
            path,
            tx,
            engine,
            adapters: Some(adapters),
            last_states: String::new(),
            removed_roles: BTreeSet::new(),
            writer: Some(StateWriter::start(state_path)),
            trace: Some(trace),
            last_identities: None,
            decisions_dirty: true,
            press: None,
        };
        runtime.record_decisions(wall, &mut vec![]);
        runtime.publish_snapshot(now, wall, vec![]).await;
        runtime
    }

    fn adapters(&self) -> &Adapters {
        self.adapters
            .as_ref()
            .expect("adapters running outside reload")
    }

    async fn handle_input(
        &mut self,
        input: Input,
        now: Instant,
        wall: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        let mut ui_events = vec![];
        let events = match input {
            Input::Event(event) => vec![event],
            Input::BridgeTelemetry(telemetry) => {
                self.snapshot.bridge_telemetry = Some(telemetry);
                vec![]
            }
            Input::Bridge { entry, decoded } => {
                let aether_status = aether_status(&entry);
                self.trace_entry(wall, entry);
                // Local replies are UI-only: never engine inputs or host sends.
                for frame in decoded.local {
                    let view = frame_view(&frame, wall, FrameDirection::Local, &self.engine);
                    push_ring(&mut self.snapshot.recent_frames, view.clone(), 2000);
                    ui_events.push(UiEvent::Frame(view));
                }
                for event in &decoded.events {
                    if let Event::Frame(frame) = event {
                        let frame = decoded.raw_received.as_ref().unwrap_or(frame);
                        let view = frame_view(frame, wall, FrameDirection::Received, &self.engine);
                        self.snapshot.last_frame_at = Some(wall);
                        push_ring(&mut self.snapshot.recent_frames, view.clone(), 2000);
                        ui_events.push(UiEvent::Frame(view));
                    }
                }
                // Only a status the adapter accepted (it emits BridgeOnline) names the board;
                // a rejected, offline or duplicate one leaves the stored identity alone.
                let accepted = decoded
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::BridgeOnline));
                self.apply_events(decoded.events, now, wall, &mut ui_events);
                if let (Some(bridge::SendKey::Id(id)), Some(status)) =
                    (decoded.result_for, decoded.press_result)
                {
                    self.complete_press_frame(&id, status, wall, &mut ui_events);
                }
                if let Some(bus) = decoded.bus {
                    self.snapshot.bridge_bus = Some(bus);
                }
                if accepted && let Some((node, boot)) = aether_status {
                    self.snapshot.bridge_node = Some(node);
                    self.snapshot.bridge_boot = Some(boot);
                }
                self.publish_snapshot(now, wall, ui_events).await;
                return Ok(());
            }
            Input::Connection { mqtt, connected } => {
                if mqtt {
                    self.trace_entry(wall, trace::TraceEntry::Connection { mqtt: connected });
                }
                let events = self.handle_connection(mqtt, connected);
                // Trace connection loss separately, never as a bridge-origin LWT.
                for event in &events {
                    if !mqtt {
                        self.trace_event(event, wall);
                    }
                }
                self.apply_events(events, now, wall, &mut ui_events);
                self.publish_snapshot(now, wall, ui_events).await;
                return Ok(());
            }
            Input::Request(Request::Command(command, reply)) => {
                self.handle_command(command, reply, now).await
            }
            Input::Request(Request::PressKey { key, role, reply }) => {
                self.start_press(key, role.as_deref(), reply, now, wall, &mut ui_events);
                if !ui_events.is_empty() {
                    self.publish_snapshot(now, wall, ui_events).await;
                }
                return Ok(());
            }
            Input::Request(Request::Show {
                role,
                deadline,
                reply,
            }) => {
                self.handle_show_request(role, deadline, reply, now, wall)
                    .await;
                return Ok(());
            }
            Input::Request(Request::ReadConfig(reply)) => {
                let _ = reply.send(read_config(&self.path).await);
                return Ok(());
            }
            Input::Request(Request::SaveConfig(text, expected, reply)) => {
                self.handle_config_save(text, expected, reply).await
            }
        };
        for event in &events {
            self.trace_event(event, wall);
        }
        self.apply_events(events, now, wall, &mut ui_events);
        self.publish_snapshot(now, wall, ui_events).await;
        Ok(())
    }

    fn handle_connection(&mut self, mqtt: bool, connected: bool) -> Vec<Event> {
        if mqtt {
            self.snapshot.connections.mqtt_connected = connected;
        } else {
            self.snapshot.connections.ha_connected = connected;
        }
        if mqtt && connected {
            self.last_states.clear();
        }
        disconnected_events(mqtt, connected, &self.engine.config)
    }

    async fn handle_command(
        &mut self,
        command: Command,
        reply: Option<oneshot::Sender<Result<(), CommandError>>>,
        now: Instant,
    ) -> Vec<Event> {
        let result = match validate_command(&command, &self.engine, now) {
            Ok(()) => {
                if let Command::SetMode(mode) = command {
                    persist_mode(mode, &self.path)
                        .await
                        .map(|text| self.state.replace_config_text(text))
                        .map_err(CommandError::from)
                } else {
                    Ok(())
                }
            }
            Err(error) => Err(error),
        };
        let success = result.is_ok();
        if success && let Command::SetMode(mode) = command {
            self.adapters().observer.set_mode(mode, &self.engine.config);
        }
        if let Some(reply) = reply {
            let _ = reply.send(result);
        } else if let Err(error) = result {
            tracing::warn!(error = %error, "MQTT command rejected");
        }
        if success {
            vec![Event::Command(command)]
        } else {
            vec![]
        }
    }

    async fn handle_show_request(
        &mut self,
        role: String,
        deadline: tokio::time::Instant,
        reply: ShowReply,
        now: Instant,
        wall: DateTime<Utc>,
    ) {
        if tokio::time::Instant::now() >= deadline {
            let _ = reply.result.send(Err(ShowError::Unavailable));
            return;
        }
        if reply.accepted.send(()).is_err() {
            return;
        }
        let result = match self.engine.validate_show(&role, now) {
            Ok(result) => result,
            Err(error) => {
                let _ = reply.result.send(Err(error));
                return;
            }
        };
        let decision = if result == ShowOutcome::Taken {
            let event = Event::Command(Command::Show(role.clone()));
            let mut ui_events = vec![];
            self.trace_event(&event, wall);
            self.apply_events([event], now, wall, &mut ui_events);
            let id = self
                .engine
                .decisions
                .iter()
                .find(|decision| decision.reason == "api_show")
                .expect("admitted show records its takeover")
                .id;
            self.publish_snapshot(now, wall, ui_events).await;
            Some(id)
        } else {
            None
        };
        let _ = reply.result.send(Ok(ShowResult {
            role,
            result,
            decision,
        }));
    }

    async fn handle_config_save(
        &mut self,
        text: String,
        expected: u64,
        reply: oneshot::Sender<Result<(), ConfigError>>,
    ) -> Vec<Event> {
        match reload(&text, expected, &self.engine.config, &self.path).await {
            Ok(config) => {
                self.state.replace_config_text(text);
                self.restart_adapters(&config).await;
                let _ = reply.send(Ok(()));
                // ConfigReloaded updates the model; the retained Online LWT performs resync.
                vec![
                    Event::BridgeOffline,
                    Event::ConfigReloaded(Arc::new(config)),
                ]
            }
            Err(error) => {
                let _ = reply.send(Err(error));
                vec![]
            }
        }
    }

    async fn restart_adapters(&mut self, config: &Config) {
        self.removed_roles.extend(
            self.engine
                .config
                .device
                .iter()
                .filter(|device| !config.device.iter().any(|new| new.role == device.role))
                .map(|device| device.role.clone()),
        );
        self.removed_roles
            .retain(|role| !config.device.iter().any(|device| &device.role == role));
        self.adapters()
            .executor
            .active
            .store(config.mode == Mode::Active, Ordering::Release);
        self.adapters
            .take()
            .expect("adapters running before reload")
            .stop()
            .await;
        self.adapters = Some(Adapters::start(
            config,
            self.tx.clone(),
            &self.removed_roles.iter().cloned().collect::<Vec<_>>(),
        ));
        self.snapshot.connections.mqtt_connected = false;
        self.snapshot.connections.ha_connected = false;
        self.last_states.clear();
    }

    fn apply_events(
        &mut self,
        events: impl IntoIterator<Item = Event>,
        now: Instant,
        wall: DateTime<Utc>,
        ui_events: &mut Vec<UiEvent>,
    ) {
        for event in events {
            if matches!(event, Event::BridgeOffline) {
                self.snapshot.bridge_bus = None;
                self.snapshot.bridge_telemetry = None;
                self.snapshot.bridge_node = None;
                self.snapshot.bridge_boot = None;
            }
            let actions = self.engine.handle(event, now, wall);
            self.record_decisions(wall, ui_events);
            for (frame, id) in self.adapters().dispatch(actions, &self.engine) {
                self.record_sent_frame(&frame, id, wall, ui_events);
            }
        }
    }

    fn record_sent_frame(
        &mut self,
        frame: &Frame,
        id: Option<String>,
        wall: DateTime<Utc>,
        ui_events: &mut Vec<UiEvent>,
    ) {
        if self.engine.config.trace.keep_days != 0 {
            self.trace_entry(
                wall,
                trace::TraceEntry::Sent {
                    bridge: self.engine.config.bridge.name().into(),
                    to: frame.to,
                    data: frame
                        .opcode
                        .into_iter()
                        .chain(frame.params.iter().copied())
                        .collect(),
                    id,
                },
            );
        }
        let view = frame_view(frame, wall, FrameDirection::Sent, &self.engine);
        push_ring(&mut self.snapshot.recent_frames, view.clone(), 2000);
        ui_events.push(UiEvent::Frame(view));
    }

    fn record_decisions(&mut self, wall: DateTime<Utc>, ui_events: &mut Vec<UiEvent>) {
        for decision in &self.engine.decisions {
            tracing::info!(event = "decision", id = decision.id, parent = ?decision.parent, role = ?decision.role, from = ?decision.from, to = ?decision.to, reason = %decision.reason);
            let view = DecisionView {
                id: decision.id,
                trigger: decision.trigger.clone(),
                parent: decision.parent,
                timestamp: wall,
                role: decision.role.clone(),
                from: decision.from,
                to: decision.to,
                reason: decision.reason.clone(),
                actions: decision
                    .actions
                    .iter()
                    .map(|action| {
                        format!(
                            "{}{}",
                            if decision.would || executor::suppressed(self.engine.mode(), action) {
                                "would: "
                            } else {
                                ""
                            },
                            serde_json::to_string(action).expect("serializable action"),
                        )
                    })
                    .collect(),
                // A service-start boundary is an observed fact, not a shadow intent.
                would: decision.would
                    || (self.engine.mode() == Mode::Shadow
                        && decision.reason != "service_started"
                        && decision.reason != "command_resync"
                        && decision.identity.is_none()),
                expectations: decision.expectations.clone(),
                verdict: decision.verdict,
                drift: decision.drift.clone(),
                identity: decision.identity.clone(),
            };
            if self.engine.config.trace.keep_days != 0 && self.trace.is_some() {
                let mut payload = serde_json::to_value(decision).expect("serializable decision");
                payload["timestamp"] = serde_json::json!(wall);
                payload["would"] = serde_json::json!(view.would);
                self.trace_entry(wall, trace::TraceEntry::Decision(payload));
            }
            push_ring(&mut self.snapshot.decisions, view.clone(), 2000);
            self.decisions_dirty = true;
            ui_events.push(UiEvent::Decision(view));
        }
        for update in &self.engine.verdicts {
            if let Some(view) = self
                .snapshot
                .decisions
                .iter_mut()
                .find(|view| view.id == update.id)
            {
                view.expectations.clone_from(&update.expectations);
                view.verdict = update.verdict;
                self.decisions_dirty = true;
                ui_events.push(UiEvent::Verdict {
                    id: update.id,
                    verdict: update.verdict,
                    expectations: update.expectations.clone(),
                });
            }
            self.trace_entry(
                wall,
                trace::TraceEntry::Verdict(
                    serde_json::to_value(update).expect("serializable verdict"),
                ),
            );
        }
    }

    fn trace_entry(&self, wall: DateTime<Utc>, entry: trace::TraceEntry) {
        if self.engine.config.trace.keep_days != 0
            && let Some(writer) = &self.trace
        {
            writer.record(wall, entry);
        }
    }

    fn trace_event(&self, event: &Event, wall: DateTime<Utc>) {
        use trace::TraceEntry;
        if let Event::ConfigReloaded(config) = event {
            if config.trace.keep_days != self.engine.config.trace.keep_days
                && let Some(writer) = &self.trace
            {
                writer.configure(wall, config.trace.keep_days);
            }
            return;
        }
        if self.engine.config.trace.keep_days == 0 {
            return;
        }
        let entry = match event {
            Event::HaState {
                entity,
                state,
                attrs,
                changed,
                updated,
            } => TraceEntry::HaState {
                entity: entity.clone(),
                state: state.clone(),
                attrs: trace_ha_attrs(attrs),
                changed: *changed,
                updated: *updated,
            },
            Event::TvPower { state, at } => TraceEntry::TvPower {
                state: *state,
                at: *at,
            },
            Event::TvDirectUnavailable => TraceEntry::TvDirectUnavailable,
            Event::ReceiverPower {
                state,
                at,
                source_code,
            } => TraceEntry::ReceiverPower {
                state: *state,
                at: *at,
                source_code: source_code.clone(),
            },
            Event::ConsolePower { role, state, at } => TraceEntry::ConsolePower {
                role: role.clone(),
                state: *state,
                at: *at,
            },
            Event::Command(command) => TraceEntry::Command(command.clone()),
            Event::Frame(_)
            | Event::BridgeOnline
            | Event::BridgeOffline
            | Event::ConfigReloaded(_)
            | Event::Tick
            | Event::ServiceStarted
            | Event::SendResult { .. } => return,
        };
        self.trace_entry(wall, entry);
    }

    async fn publish_snapshot(
        &mut self,
        now: Instant,
        wall: DateTime<Utc>,
        ui_events: Vec<UiEvent>,
    ) {
        update_snapshot(&mut self.snapshot, &self.engine, now, wall);
        let entity_states = entity_states(&self.snapshot);
        if self.snapshot.connections.mqtt_connected && entity_states != self.last_states {
            self.adapters().executor.mqtt.states(&self.snapshot);
            self.last_states = entity_states;
        }
        let identities_changed = self
            .last_identities
            .as_ref()
            .is_none_or(|saved| !PersistedState::identities_match(saved, &self.engine));
        if self.decisions_dirty || identities_changed {
            let saved = PersistedState::capture(&self.engine, &self.snapshot.decisions);
            match serde_json::to_vec(&saved) {
                Ok(bytes) => {
                    self.writer
                        .as_ref()
                        .expect("state writer running")
                        .submit(bytes);
                    if identities_changed && let Some(writer) = &self.trace {
                        writer.identities(saved.identities.clone());
                    }
                    self.last_identities = Some(saved.identities);
                    self.decisions_dirty = false;
                }
                Err(error) => {
                    tracing::warn!(error = %error, "cannot encode persisted state; continuing")
                }
            }
        }
        self.state.publish(self.snapshot.clone(), ui_events);
    }

    async fn expire_press(
        &mut self,
        rx: &mut mpsc::Receiver<Input>,
        deadline: tokio::time::Instant,
    ) -> anyhow::Result<()> {
        // Results and observations share the bridge FIFO. Honor a correlated
        // result already in the queue, but bound the drain to that prefix so
        // a continuing flood of other inputs cannot postpone the timer.
        for _ in 0..rx.len() {
            let Ok(input) = rx.try_recv() else { break };
            self.handle_input(input, Instant::now(), Utc::now()).await?;
            if self.press.as_ref().map(press::InFlight::deadline) != Some(deadline) {
                return Ok(());
            }
        }
        let wall = Utc::now();
        let mut ui_events = vec![];
        self.finish_press_window(wall, &mut ui_events);
        if !ui_events.is_empty() {
            self.publish_snapshot(Instant::now(), wall, ui_events).await;
        }
        Ok(())
    }

    async fn run_loop(
        &mut self,
        rx: &mut mpsc::Receiver<Input>,
        shutdown: impl Future<Output = ()>,
    ) -> anyhow::Result<()> {
        tokio::pin!(shutdown);
        loop {
            let deadline = self
                .engine
                .next_deadline()
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
            let press_deadline = self.press.as_ref().map(press::InFlight::deadline);
            let input = tokio::select! {
                _ = &mut shutdown => break,
                _ = tokio::time::sleep_until(press_deadline.unwrap_or(deadline.into())), if press_deadline.is_some() => {
                    self.expire_press(rx, press_deadline.expect("press deadline armed")).await?;
                    continue;
                }
                _ = tokio::time::sleep_until(deadline.into()) => Input::Event(Event::Tick),
                input = rx.recv() => match input { Some(input) => input, None => break },
            };
            self.handle_input(input, Instant::now(), Utc::now()).await?;
        }
        let wall = Utc::now();
        let mut ui_events = vec![];
        self.interrupt_press(wall, &mut ui_events);
        if !ui_events.is_empty() {
            self.publish_snapshot(Instant::now(), wall, ui_events).await;
        }
        if let Some(writer) = self.writer.take() {
            writer.flush().await;
        }
        if let Some(writer) = self.trace.take() {
            writer.flush().await;
        }
        Ok(())
    }
}

pub async fn run(config: Config, config_text: String, path: PathBuf) -> anyhow::Result<()> {
    let state = AppState::new(config.clone(), config_text);
    state.set_trace_directory(state_directory(&path).to_path_buf());
    let listener = tokio::net::TcpListener::bind(config.web.bind).await?;
    let (shutdown, mut stopped) = watch::channel(false);
    let mut server = tokio::spawn({
        let router = crate::web::router(state.clone());
        async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = stopped.wait_for(|value| *value).await;
                })
                .await
        }
    });
    let (tx, mut rx) = mpsc::channel(256);
    state.attach(tx.clone());
    let adapters = Adapters::start(&config, tx.clone(), &[]);
    // The retained bridge LWT initiates the single startup resync.
    let mut runtime = Runtime::new(state, path, tx, config, adapters).await;
    runtime.run_loop(&mut rx, shutdown_signal()).await?;
    let _ = shutdown.send(true);
    runtime
        .adapters
        .take()
        .expect("adapters running at shutdown")
        .stop()
        .await;
    match tokio::time::timeout(Duration::from_secs(2), &mut server).await {
        Ok(result) => result??,
        Err(_) => {
            tracing::warn!("HTTP drain timed out; closing remaining streams");
            server.abort();
        }
    }
    Ok(())
}
async fn shutdown_signal() {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("install SIGTERM handler");
    tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
}
fn disconnected_events(mqtt: bool, connected: bool, config: &Config) -> Vec<Event> {
    if connected {
        return vec![];
    }
    if mqtt {
        return vec![Event::BridgeOffline];
    }
    let mut entities: BTreeSet<_> = [
        &config.tv.entity,
        &config.receiver.entity,
        &config.sonos.entity,
    ]
    .into_iter()
    .cloned()
    .collect();
    entities.extend(config.device.iter().filter_map(|d| d.media_player.clone()));
    entities
        .into_iter()
        .map(|entity| Event::HaState {
            entity,
            state: "unknown".into(),
            attrs: Default::default(),
            changed: None,
            updated: None,
        })
        .collect()
}
fn push_ring<T>(items: &mut VecDeque<T>, item: T, max: usize) {
    if items.len() == max {
        items.pop_front();
    }
    items.push_back(item);
}

fn state_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn trace_ha_attrs(
    attrs: &std::collections::BTreeMap<String, serde_json::Value>,
) -> serde_json::Value {
    serde_json::Value::Object(
        crate::engine::HA_ATTRS
            .iter()
            .filter_map(|key| {
                attrs
                    .get(*key)
                    .map(|value| ((*key).to_owned(), value.clone()))
            })
            .collect(),
    )
}

fn validate_command(command: &Command, engine: &Engine, now: Instant) -> Result<(), CommandError> {
    let error = match command {
        Command::Show(_) => Some("use the machine show API"),
        Command::Resync if !engine.bridge_online => Some("bridge is offline"),
        Command::Resync if engine.resync_running(now) => Some("a resync is already running"),
        Command::Identify(la) if *la >= 15 => Some("identify address must be 0–14"),
        Command::Forget(la) if *la >= 15 => Some("forget address must be 0–14"),
        Command::Forget(la) if *la == engine.bus.bridge => Some("cannot forget the bridge"),
        Command::Forget(la) if !engine.bus.entries.contains_key(la) => {
            Some("unknown logical address")
        }
        Command::SendRaw { to, data }
            if *to > 15 || data.is_empty() || data.len() > engine.config.bridge.max_raw_bytes() =>
        {
            Some("invalid CEC destination or payload length")
        }
        Command::Identify(la) if *la == engine.bus.bridge => Some("cannot identify the bridge"),
        Command::Takeover(role) | Command::Standby(role) if !engine.roles.contains_key(role) => {
            Some("unknown role")
        }
        Command::Takeover(role) | Command::Standby(role)
            if engine.identity.blocked.contains(role) =>
        {
            Some("role has an identity conflict")
        }
        Command::Takeover(_) | Command::Standby(_) | Command::AllOff | Command::Forget(_)
            if engine.warming =>
        {
            Some("bridge is warming")
        }
        _ => None,
    };
    error.map_or(Ok(()), |error| Err(CommandError::Invalid(error.into())))
}
/// Rejects edits to restart-gated settings; the web config editor runs it on every validate.
pub fn validate_reload(config: &Config, current: &Config) -> Result<(), ConfigError> {
    for (name, changed) in [
        (
            "web/auth",
            toml::to_string(&config.web)? != toml::to_string(&current.web)?,
        ),
        (
            "mqtt",
            toml::to_string(&config.mqtt)? != toml::to_string(&current.mqtt)?,
        ),
        (
            "home_assistant",
            toml::to_string(&config.home_assistant)? != toml::to_string(&current.home_assistant)?,
        ),
        (
            "tv.wake",
            toml::to_string(&config.tv.wake)? != toml::to_string(&current.tv.wake)?,
        ),
        (
            "tv.off",
            toml::to_string(&config.tv.off)? != toml::to_string(&current.tv.off)?,
        ),
    ] {
        if changed {
            return Err(ConfigError::Validation(format!(
                "{name} changes require a restart; edit the mounted config while stopped"
            )));
        }
    }
    Ok(())
}
/// Hash of a configuration text: the stale-file guard compares the file against the one an
/// editor started from. Stable within one process, which is all the guard needs.
pub(crate) fn config_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}
pub(crate) async fn read_config(path: &Path) -> Result<String, ConfigError> {
    Ok(tokio::fs::read_to_string(path).await?)
}
/// Validates `text` and writes it when the file still hashes to `expected`. The file is
/// re-read right before the write, inside the runtime's serialized input loop, so an
/// external edit or a mode switch since the editor read it is refused, not overwritten.
/// Not a lock: a writer outside this process racing the final read→rename is not covered.
pub(crate) async fn reload(
    text: &str,
    expected: u64,
    current: &Config,
    path: &Path,
) -> Result<Config, ConfigError> {
    let mut config = Config::parse(text)?;
    validate_reload(&config, current)?;
    config.secrets = current.secrets.clone();
    if config_hash(&read_config(path).await?) != expected {
        return Err(ConfigError::Changed);
    }
    persist_bytes(path, text.as_bytes()).await?;
    Ok(config)
}
#[cfg(test)]
pub async fn persist(config: &Config, path: &Path) -> Result<(), ConfigError> {
    persist_bytes(path, config.redacted_text()?.as_bytes()).await
}
async fn persist_mode(mode: Mode, path: &Path) -> Result<String, ConfigError> {
    #[derive(serde::Deserialize)]
    struct ModeSpan {
        mode: toml::Spanned<Mode>,
    }
    let mut text = tokio::fs::read_to_string(path).await?;
    Config::parse(&text)?;
    let span: ModeSpan = toml::from_str(&text).map_err(|_| ConfigError::Parse)?;
    text.replace_range(span.mode.span(), &format!("\"{mode}\""));
    persist_bytes(path, text.as_bytes()).await?;
    Ok(text)
}
async fn persist_bytes(path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    use tokio::io::AsyncWriteExt;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temporary = parent.join(format!(".choregos-{}.tmp", uuid::Uuid::new_v4()));
    let result = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .await?;
        file.write_all(bytes).await?;
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(&temporary, path).await?;
        if let Err(error) = async {
            tokio::fs::File::open(parent).await?.sync_all().await
        }
        .await
        {
            tracing::warn!(error = %error, "file renamed but directory sync failed; crash durability is not guaranteed");
        }
        Ok::<(), std::io::Error>(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    result.map_err(ConfigError::from)
}
fn entity_states(snapshot: &Snapshot) -> String {
    format!(
        "{:?}{:?}{:?}{:?}{:?}{:?}{:?}{:?}",
        snapshot.mode,
        snapshot.bridge_online,
        snapshot.active_role,
        snapshot.conflicts.len(),
        snapshot.bridge_telemetry,
        snapshot
            .roles
            .iter()
            .map(|role| role.power)
            .collect::<Vec<_>>(),
        snapshot
            .decisions
            .iter()
            .rev()
            .find(|decision| !matches!(
                decision.verdict,
                crate::action::Verdict::None | crate::action::Verdict::Pending
            ))
            .map(|decision| (decision.id, decision.verdict)),
        snapshot.drift,
    )
}

fn update_snapshot(snapshot: &mut Snapshot, engine: &Engine, now: Instant, wall: DateTime<Utc>) {
    snapshot.mode = engine.mode();
    snapshot.warming = engine.warming;
    snapshot.bridge_online = engine.bridge_online;
    snapshot.bridge_logical_address = engine.bus.bridge;
    snapshot.bridge_max_raw_bytes = engine.config.bridge.max_raw_bytes();
    snapshot.active_role = engine.intent.active_role.clone();
    snapshot.intent = engine.intent.clone();
    snapshot.tv_direct = engine.tv_direct;
    snapshot.receiver_direct = engine.receiver_direct;
    snapshot.drift = engine.drift();
    snapshot.off_deadline = engine.off_deadline().map(|deadline| {
        let remaining = chrono::Duration::from_std(deadline.saturating_duration_since(now))
            .unwrap_or(chrono::Duration::MAX);
        wall.checked_add_signed(remaining)
            .unwrap_or(DateTime::<Utc>::MAX_UTC)
    });
    snapshot.conflicts = engine.identity.conflicts.clone();
    snapshot.connections.bridge_online = engine.bridge_online;
    snapshot.connections.mode = engine.mode();
    let timestamp = |seen: Instant| {
        wall - chrono::Duration::from_std(now.saturating_duration_since(seen)).unwrap_or_default()
    };
    let previous: std::collections::BTreeMap<String, u8> = snapshot
        .roles
        .iter()
        .filter_map(|role| Some((role.role.clone(), role.last_logical_address?)))
        .collect();
    let roles = engine
        .config
        .device
        .iter()
        .map(|device| {
            let la = engine.identity.roles.get(&device.role).copied();
            let entry = la.and_then(|la| engine.bus.entries.get(&la));
            let restored_la = engine
                .bus
                .entries
                .iter()
                .find(|&(&address, entry)| {
                    la.is_none()
                        && !entry.verified
                        && crate::identity::matches(device, address, entry, engine.bus.bridge)
                })
                .map(|(&address, _)| address);
            // View only: the engine keeps no memory of an address it no longer binds.
            let last_logical_address = la
                .or(restored_la)
                .or_else(|| previous.get(&device.role).copied())
                .or_else(|| {
                    snapshot
                        .decisions
                        .iter()
                        .rev()
                        .find(|row| {
                            row.reason == "identity_lost"
                                && row.role.as_deref() == Some(device.role.as_str())
                        })
                        .and_then(DecisionView::trigger_logical_address)
                });
            RoleView {
                role: device.role.clone(),
                name: device.name.clone(),
                source: device.source.clone(),
                power: engine.roles[&device.role].power,
                logical_address: la,
                last_logical_address,
                physical_address: entry.and_then(|e| e.physical).map(physical_address),
                vendor: entry.and_then(|e| e.vendor).map(|v| format!("{v:06X}")),
                osd: entry.and_then(|e| e.osd.clone()),
                last_event: engine.roles[&device.role].last_event.clone(),
                last_seen: entry.and_then(|e| e.last_seen).map(timestamp),
                conflicted: engine.identity.blocked.contains(&device.role),
                restored: restored_la.is_some(),
                direct: engine.roles[&device.role].direct,
                probe_configured: device.probe.is_some(),
                media_player: device.media_player.clone(),
            }
        })
        .collect();
    snapshot.roles = roles;
    snapshot.bus = engine
        .bus
        .entries
        .iter()
        .map(|(&la, entry)| BusEntryView {
            logical_address: la,
            physical_address: entry.physical.map(physical_address),
            device_type: entry.device_type,
            vendor: entry.vendor.map(|v| format!("{v:06X}")),
            osd: entry.osd.clone(),
            power: entry.power,
            last_seen: entry.last_seen.map(timestamp),
            identified: entry.identified,
            verified: entry.verified,
            matched_role: engine
                .identity
                .roles
                .iter()
                .find(|(_, addr)| **addr == la)
                .map(|(r, _)| r.clone()),
            confirmed_at: entry.confirmed_at,
            next_identify_at: engine
                .bridge_online
                .then(|| engine.bus.next_identify_at(la))
                .flatten()
                .map(|due| {
                    wall + chrono::Duration::from_std(due.saturating_duration_since(now))
                        .unwrap_or_default()
                }),
        })
        .collect();
    let entity = |id: &str| {
        let value = engine.ha.get(id);
        HaEntityView {
            entity: id.into(),
            state: value
                .map(|v| v.state.clone())
                .unwrap_or_else(|| "unknown".into()),
            attributes: value.map(|v| v.attrs.clone()).unwrap_or_default(),
            last_changed: value.and_then(|v| v.changed),
        }
    };
    snapshot.ha = HaView {
        tv: entity(&engine.config.tv.entity),
        receiver: entity(&engine.config.receiver.entity),
        sonos: entity(&engine.config.sonos.entity),
        media_players: engine
            .config
            .device
            .iter()
            .filter_map(|d| d.media_player.as_deref())
            .map(entity)
            .collect(),
    };
}
/// The node and boot counter an aether status names, for the bridge drawer.
fn aether_status(entry: &trace::TraceEntry) -> Option<(String, u32)> {
    let trace::TraceEntry::AetherStatus { node, payload } = entry else {
        return None;
    };
    let boot = payload.get("boot")?.as_u64()?;
    Some((node.clone(), u32::try_from(boot).ok()?))
}
fn frame_view(
    frame: &Frame,
    timestamp: DateTime<Utc>,
    direction: FrameDirection,
    engine: &Engine,
) -> FrameView {
    let name = |la| {
        engine
            .identity
            .roles
            .iter()
            .find(|(_, addr)| **addr == la)
            .map(|(r, _)| r.clone())
            .unwrap_or_else(|| {
                if la == 15 {
                    "broadcast".into()
                } else if la == engine.bus.bridge {
                    "bridge".into()
                } else {
                    format!("LA {la}")
                }
            })
    };
    FrameView {
        timestamp,
        direction,
        from: frame.from,
        to: frame.to,
        from_name: name(frame.from),
        to_name: name(frame.to),
        opcode: frame.opcode,
        opcode_name: frame.opcode.map(opcode::name).unwrap_or("Poll").into(),
        params: frame.params.clone(),
        data: frame.data(),
        ack: frame.ack,
    }
}

#[cfg(test)]
mod bridge_identity_tests;
#[cfg(test)]
mod loop_tests;
#[cfg(test)]
mod redesign_tests;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_states_fingerprint_tracks_drift_only_changes_and_is_stable_otherwise() {
        use crate::action::{DriftDetail, Field, Via};
        let config = Config::parse(include_str!("../../choregos.example.toml")).unwrap();
        let mut snapshot = AppState::new(config, String::new()).snapshot();
        let empty = entity_states(&snapshot);
        assert_eq!(empty, entity_states(&snapshot.clone()));
        snapshot.drift.push(DriftDetail {
            subject: "receiver".into(),
            field: Field::Power,
            intended: "on".into(),
            observed: "off".into(),
            via: Via::Ha,
            since: DateTime::<Utc>::UNIX_EPOCH,
        });
        let open = entity_states(&snapshot);
        assert_ne!(empty, open);
        assert_eq!(open, entity_states(&snapshot.clone()));
        snapshot.drift[0].observed = "idle".into();
        assert_ne!(open, entity_states(&snapshot));
        snapshot.drift[0].observed = "off".into();
        assert_eq!(open, entity_states(&snapshot));
        snapshot.drift[0].since += chrono::Duration::seconds(1);
        assert_ne!(open, entity_states(&snapshot));
        snapshot.drift.clear();
        assert_eq!(empty, entity_states(&snapshot));
    }

    #[test]
    fn drift_snapshot_tracks_open_set_and_last_decision_sensor_ignores_drift_rows() {
        use crate::action::Verdict;
        let mut config = Config::parse(include_str!("../../choregos.example.toml")).unwrap();
        config.mode = Mode::Active;
        let mut snapshot = AppState::new(config.clone(), String::new()).snapshot();
        let now = Instant::now();
        let wall = DateTime::<Utc>::UNIX_EPOCH;
        let receiver = config.receiver.entity.clone();
        let mut engine = Engine::new(config, now, vec![], 1);
        engine.intent.power = crate::state::RoomPower::On;
        let input = |state: &str, seconds| Event::HaState {
            entity: receiver.clone(),
            state: state.into(),
            attrs: Default::default(),
            changed: Some(wall + chrono::Duration::seconds(seconds)),
            updated: None,
        };
        engine.handle(
            input("off", 4),
            now + Duration::from_secs(4),
            wall + chrono::Duration::seconds(4),
        );
        engine.handle(
            Event::Tick,
            now + Duration::from_secs(34),
            wall + chrono::Duration::seconds(34),
        );
        update_snapshot(&mut snapshot, &engine, now + Duration::from_secs(34), wall);
        assert_eq!(snapshot.drift.len(), 1);
        let settled: DecisionView = serde_json::from_value(serde_json::json!({
            "id":99,"trigger":{"kind":"timer","name":"room_off"},"parent":null,
            "timestamp":wall,"role":null,"from":null,"to":null,"reason":"off_timer_expired",
            "actions":[],"would":false,"verdict":"achieved"
        }))
        .unwrap();
        snapshot.decisions.push_back(settled);
        let mut drift = serde_json::to_value(&engine.decisions[0]).unwrap();
        drift["timestamp"] = serde_json::json!(wall);
        drift["would"] = serde_json::json!(false);
        snapshot
            .decisions
            .push_back(serde_json::from_value(drift).unwrap());
        assert_eq!(snapshot.decisions.back().unwrap().verdict, Verdict::None);
        let (mqtt, mut events) = mqtt::Mqtt::test_transport(true, 32);
        mqtt.states(&snapshot);
        events.clean();
        let payload = events
            .pending
            .iter()
            .find_map(|request| match request {
                rumqttc::Request::Publish(p) if p.topic == "choregos/state/last_decision" => {
                    Some(serde_json::from_slice::<serde_json::Value>(&p.payload).unwrap())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(payload["id"], 99);
        assert_eq!(payload["verdict"], "achieved");
        engine.handle(
            input("on", 35),
            now + Duration::from_secs(35),
            wall + chrono::Duration::seconds(35),
        );
        update_snapshot(&mut snapshot, &engine, now + Duration::from_secs(35), wall);
        assert!(snapshot.drift.is_empty());
        assert_eq!(engine.decisions[0].reason, "drift_resolved");
    }
    #[tokio::test]
    async fn atomic_persistence_roundtrips_and_failed_edits_preserve_original() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("choregos.toml");
        let mut config = Config::parse(include_str!("../../choregos.example.toml")).unwrap();
        persist(&config, &path).await.unwrap();
        let original = tokio::fs::read_to_string(&path).await.unwrap();
        let base = config_hash(&original);
        assert!(reload("not valid = [", base, &config, &path).await.is_err());
        let mut changed_web = config.clone();
        changed_web.web.bind.set_port(9000);
        let error = reload(&changed_web.redacted_text().unwrap(), base, &config, &path)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("restart"));
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), original);
        config.mode = Mode::Active;
        persist(&config, &path).await.unwrap();
        assert_eq!(
            Config::parse(&tokio::fs::read_to_string(&path).await.unwrap())
                .unwrap()
                .mode,
            Mode::Active
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn rejects_unsafe_manual_commands_before_acknowledging() {
        let config = Config::parse(include_str!("../../choregos.example.toml")).unwrap();
        let now = Instant::now();
        let engine = Engine::new(config, now, vec![], 1);
        for command in [
            Command::Identify(15),
            Command::Identify(engine.bus.bridge),
            Command::SendRaw {
                to: 16,
                data: vec![0x36],
            },
            Command::SendRaw {
                to: 4,
                data: vec![],
            },
            Command::SendRaw {
                to: 4,
                data: vec![0; 15],
            },
            Command::Takeover("missing".into()),
            Command::AllOff,
        ] {
            assert!(validate_command(&command, &engine, now).is_err());
        }
        assert!(validate_command(&Command::SetMode(Mode::Shadow), &engine, now).is_ok());
        assert!(
            validate_command(
                &Command::SendRaw {
                    to: 4,
                    data: vec![0; 14],
                },
                &engine,
                now,
            )
            .is_ok()
        );
    }

    #[test]
    fn forget_rejects_invalid_bridge_and_unknown_addresses_but_allows_restored_entries() {
        let config = Config::parse(include_str!("../../choregos.example.toml")).unwrap();
        let now = Instant::now();
        let mut engine = Engine::new(config, now, vec![], 1);
        for (la, message) in [
            (15, "forget address must be 0–14"),
            (u8::MAX, "forget address must be 0–14"),
            (engine.bus.bridge, "cannot forget the bridge"),
            (3, "unknown logical address"),
        ] {
            let error = validate_command(&Command::Forget(la), &engine, now).unwrap_err();
            assert_eq!(error.to_string(), format!("invalid command: {message}"));
        }
        engine.bus.restore(
            vec![LearnedIdentity {
                la: 3,
                physical: Some(0x2500),
                vendor: Some(0x123456),
                osd: Some("Disconnected adapter".into()),
                device_type: Some(3),
                confirmed_at: Utc::now(),
            }],
            now,
        );
        assert!(engine.warming);
        assert_eq!(engine.mode(), Mode::Shadow);
        assert_eq!(
            validate_command(&Command::Forget(3), &engine, now)
                .unwrap_err()
                .to_string(),
            "invalid command: bridge is warming"
        );
        engine.handle(Event::Tick, now + Duration::from_secs(3), Utc::now());
        assert!(!engine.warming);
        assert!(
            validate_command(&Command::Forget(3), &engine, now + Duration::from_secs(3)).is_ok()
        );
    }

    #[test]
    fn forgetting_an_identity_invalidates_and_removes_it_from_the_next_saved_state() {
        let now = Instant::now();
        let wall: DateTime<Utc> = "2026-10-27T12:00:00Z".parse().unwrap();
        let config = Config::parse(include_str!("../../choregos.example.toml")).unwrap();
        let identities = [(3, 0x2500), (4, 0x2100)]
            .into_iter()
            .map(|(la, physical)| LearnedIdentity {
                la,
                physical: Some(physical),
                vendor: Some(0x123456),
                osd: Some("CEC adapter".into()),
                device_type: Some(3),
                confirmed_at: wall,
            })
            .collect();
        let mut engine = Engine::new(config, now, identities, 1);
        let decisions = VecDeque::new();
        let saved = PersistedState::capture(&engine, &decisions);
        assert_eq!(saved.identities.len(), 2);
        assert!(PersistedState::identities_match(&saved.identities, &engine));

        engine.handle(Event::Command(Command::Forget(3)), now, wall);
        assert!(!PersistedState::identities_match(
            &saved.identities,
            &engine
        ));
        let next = PersistedState::capture(&engine, &decisions);
        assert!(PersistedState::identities_match(&next.identities, &engine));
        assert_eq!(
            next.identities
                .iter()
                .map(|identity| identity.la)
                .collect::<Vec<_>>(),
            [4]
        );
    }

    #[test]
    fn snapshots_expose_the_configured_bridge_address_and_refresh_it_after_reload() {
        let mut config = Config::parse(include_str!("../../choregos.example.toml")).unwrap();
        config.bridge = crate::config::BridgeConfig::Tasmota {
            topic: config.bridge.name().into(),
            logical_address: 14,
        };
        let state = AppState::new(config.clone(), String::new());
        let mut snapshot = state.snapshot();
        assert_eq!(snapshot.bridge_logical_address, 14);

        let now = Instant::now();
        let mut engine = Engine::new(config.clone(), now, vec![], 1);
        config.bridge = crate::config::BridgeConfig::Tasmota {
            topic: config.bridge.name().into(),
            logical_address: 0,
        };
        engine.handle(Event::ConfigReloaded(Arc::new(config)), now, Utc::now());
        update_snapshot(&mut snapshot, &engine, now, Utc::now());
        assert_eq!(snapshot.bridge_logical_address, 0);
    }

    #[test]
    fn roles_matching_only_a_restored_unverified_entry_read_as_restored_not_bound() {
        let config = Config::parse(include_str!("../../choregos.example.toml")).unwrap();
        let now = Instant::now();
        let wall: DateTime<Utc> = "2026-10-27T12:00:00Z".parse().unwrap();
        // The streamer's vendor key, restored from the state file and not yet re-confirmed.
        let identities = vec![LearnedIdentity {
            la: 4,
            physical: Some(0x2100),
            vendor: Some(0x0010FA),
            osd: Some("Streamer".into()),
            device_type: Some(4),
            confirmed_at: wall,
        }];
        let engine = Engine::new(config.clone(), now, identities, 1);
        let mut snapshot = AppState::new(config, String::new()).snapshot();
        update_snapshot(&mut snapshot, &engine, now, wall);
        let role = |name: &str| {
            snapshot
                .roles
                .iter()
                .find(|role| role.role == name)
                .unwrap()
        };
        let streamer = role("streamer");
        assert_eq!(streamer.logical_address, None);
        assert!(streamer.restored);
        assert_eq!(streamer.last_logical_address, Some(4));
        // Kodi matches by OSD name, which the restored entry does not carry.
        assert!(!role("kodi").restored);
    }

    #[test]
    fn a_role_keeps_its_last_address_after_forget_or_conflict_unbinds_it() {
        let config = Config::parse(include_str!("../../choregos.example.toml")).unwrap();
        let now = Instant::now() + Duration::from_secs(4);
        let wall: DateTime<Utc> = "2026-11-07T12:00:00Z".parse().unwrap();
        let streamer = |snapshot: &Snapshot| {
            snapshot
                .roles
                .iter()
                .find(|role| role.role == "streamer")
                .map(|role| (role.logical_address, role.last_logical_address))
                .unwrap()
        };
        let bound = |la: u8| {
            let mut engine = Engine::new(config.clone(), now - Duration::from_secs(4), vec![], 1);
            let mut snapshot = AppState::new(config.clone(), String::new()).snapshot();
            for data in ["84210004", "870010FA"] {
                engine.handle(
                    Event::Frame(Frame::from_hex(la, 15, data).unwrap()),
                    now,
                    wall,
                );
            }
            update_snapshot(&mut snapshot, &engine, now, wall);
            assert_eq!(streamer(&snapshot), (Some(la), Some(la)));
            assert_eq!(engine.roles["streamer"].power, RolePower::Off);
            (engine, snapshot)
        };

        // Forget while Off: no transition, so no identity_lost row records the address.
        let (mut engine, mut snapshot) = bound(4);
        engine.handle(Event::Command(Command::Forget(4)), now, wall);
        update_snapshot(&mut snapshot, &engine, now, wall);
        assert_eq!(streamer(&snapshot), (None, Some(4)));

        // A second verified match blocks the role; blocked roles never get identity_lost.
        let (mut engine, mut snapshot) = bound(4);
        for data in ["84220004", "870010FA"] {
            engine.handle(
                Event::Frame(Frame::from_hex(9, 15, data).unwrap()),
                now,
                wall,
            );
        }
        update_snapshot(&mut snapshot, &engine, now, wall);
        assert!(snapshot.conflicts.iter().any(|c| c.roles == ["streamer"]));
        assert_eq!(streamer(&snapshot), (None, Some(4)));

        // A fresh service (no previous snapshot) falls back to the ring's identity_lost row.
        let mut fresh = AppState::new(config.clone(), String::new()).snapshot();
        fresh.decisions.push_back(
            serde_json::from_value(serde_json::json!({
                "id": 7, "trigger": {"kind": "command", "command": {"kind": "forget", "data": 6}},
                "parent": null, "timestamp": "2026-11-07T11:00:00Z", "role": "streamer",
                "from": "on", "to": "off", "reason": "identity_lost", "actions": [],
                "would": false
            }))
            .unwrap(),
        );
        let engine = Engine::new(config, now, vec![], 1);
        update_snapshot(&mut fresh, &engine, now, wall);
        assert_eq!(streamer(&fresh), (None, Some(6)));
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;
    fn config() -> Config {
        Config::parse(include_str!("../../choregos.example.toml")).unwrap()
    }

    #[tokio::test]
    async fn secret_destination_edits_require_restart_before_any_write_or_resolution() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("choregos.toml");
        let current = config();
        persist(&current, &path).await.unwrap();
        let original = tokio::fs::read_to_string(&path).await.unwrap();
        for kind in 0..6 {
            let mut changed = current.clone();
            match kind {
                0 => changed.web.public_url = "https://other.example.com".into(),
                1 => changed.mqtt.host = "mqtt.other.example.com".into(),
                2 => changed.home_assistant.url = "https://ha.other.example.com".into(),
                3 => {
                    changed.tv.wake = crate::config::WakeConfig::Http {
                        url: "https://wake.other.example.com".into(),
                        header: "Authorization".into(),
                        token_env: "CHOREGOS_LOCAL_PASSWORD".into(),
                    }
                }
                4 => {
                    changed.tv.off = crate::config::TvOffConfig::Webos {
                        host: "tv.other.example.com".into(),
                        port: 3001,
                        key_env: "CHOREGOS_LOCAL_PASSWORD".into(),
                    }
                }
                _ => changed.mqtt.username = "other".into(),
            }
            let error = reload(
                &changed.redacted_text().unwrap(),
                config_hash(&original),
                &current,
                &path,
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains("restart"));
            assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), original);
        }
        let text = original.replace("off_delay_s = 3", "off_delay_s = 4");
        assert_eq!(
            reload(&text, config_hash(&original), &current, &path)
                .await
                .unwrap()
                .timing
                .off_delay_s,
            4
        );
    }

    #[tokio::test]
    async fn a_file_edited_since_it_was_read_is_refused_not_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("choregos.toml");
        let current = config();
        tokio::fs::write(&path, include_str!("../../choregos.example.toml"))
            .await
            .unwrap();
        let read = read_config(&path).await.unwrap();
        assert!(read.contains("off_delay_s = 3"));
        let edit = format!("{read}# operator note\n");
        // Someone edits the mounted file after the editor read it.
        let external = read.replacen("off_delay_s = 3", "off_delay_s = 17", 1);
        tokio::fs::write(&path, &external).await.unwrap();
        let error = reload(&edit, config_hash(&read), &current, &path)
            .await
            .unwrap_err();
        assert!(matches!(error, ConfigError::Changed), "{error}");
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), external);
        // Read again, the same edit lands on top of the external one.
        let edit = format!("{external}# operator note\n");
        let saved = reload(&edit, config_hash(&external), &current, &path)
            .await
            .unwrap();
        assert_eq!(saved.timing.off_delay_s, 17);
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), edit);
    }

    #[tokio::test]
    async fn mode_persistence_preserves_comments_order_and_unrelated_manual_edits() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("choregos.toml");
        let text = include_str!("../../choregos.example.toml")
            .replacen("mode = \"shadow\"", "mode = 'shadow'", 1)
            .replace("off_delay_s = 3", "off_delay_s = 9");
        tokio::fs::write(&path, &text).await.unwrap();
        persist_mode(Mode::Active, &path).await.unwrap();
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            text.replacen("'shadow'", "\"active\"", 1)
        );
        persist_mode(Mode::Shadow, &path).await.unwrap();
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            text.replacen("'shadow'", "\"shadow\"", 1)
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn connection_failures_become_model_events_and_invalidate_every_tracked_ha_state() {
        let config = config();
        let now = Instant::now();
        let wall = Utc::now();
        assert!(matches!(
            disconnected_events(true, false, &config).as_slice(),
            [Event::BridgeOffline]
        ));
        assert!(disconnected_events(true, true, &config).is_empty());
        let mut engine = Engine::new(config.clone(), now, vec![], 1);
        engine.handle(
            Event::HaState {
                entity: config.tv.entity.clone(),
                state: "on".into(),
                attrs: Default::default(),
                changed: None,
                updated: None,
            },
            now,
            wall,
        );
        for event in disconnected_events(false, false, &config) {
            engine.handle(event, now, wall);
        }
        assert_eq!(engine.ha[&config.tv.entity].state, "unknown");
        assert_eq!(engine.ha[&config.receiver.entity].state, "unknown");
        assert_eq!(engine.ha[&config.sonos.entity].state, "unknown");
        assert!(
            config
                .device
                .iter()
                .filter_map(|d| d.media_player.as_ref())
                .all(|e| engine.ha[e].state == "unknown")
        );
    }

    #[test]
    fn bounded_rings_evict_oldest_without_reordering_survivors() {
        let mut ring = VecDeque::new();
        for value in 0..5 {
            push_ring(&mut ring, value, 3);
        }
        assert_eq!(ring, [2, 3, 4]);
    }

    #[tokio::test]
    async fn full_ordered_queue_cannot_delay_fast_cec_replies() {
        let mut config = config();
        config.mode = Mode::Active;
        let now = Instant::now();
        let engine = Engine::new(config, now, vec![], 1);
        let (mqtt, mut eventloop) = mqtt::Mqtt::test_transport(true, 16);
        let (ha, _) = ha::Ha::fake();
        let executor = Arc::new(executor::Executor {
            mqtt,
            ha,
            active: Arc::new(AtomicBool::new(true)),
        });
        let (effects, _rx) = mpsc::channel(1);
        effects
            .try_send((engine.config.clone(), vec![Action::WakeTv]))
            .unwrap();
        let adapters = Adapters {
            observer: Arc::new(observe::Observer::new(
                mpsc::channel(1).0,
                executor.active.clone(),
            )),
            executor,
            effects,
            worker: tokio::spawn(std::future::pending()),
            mqtt_task: tokio::spawn(std::future::pending()),
            ha_task: tokio::spawn(std::future::pending()),
        };
        let frames = adapters.dispatch(
            vec![
                Action::WakeTv,
                Action::CecSend {
                    to: 4,
                    data: vec![0x90, 0],
                },
            ],
            &engine,
        );
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0.data(), "9000");
        eventloop.clean();
        assert_eq!(eventloop.pending.len(), 1);
        adapters.worker.abort();
        adapters.mqtt_task.abort();
        adapters.ha_task.abort();
    }

    #[tokio::test]
    async fn adapter_shutdown_drains_ordered_work_before_stopping_transports() {
        let config = Arc::new(config());
        let (mqtt, _eventloop) = mqtt::Mqtt::test_transport(false, 16);
        let (ha, _) = ha::Ha::fake();
        let executor = Arc::new(executor::Executor {
            mqtt,
            ha,
            active: Arc::new(AtomicBool::new(false)),
        });
        let (effects, mut rx) = mpsc::channel(4);
        let (observed, mut received) = mpsc::unbounded_channel();
        let worker = tokio::spawn(async move {
            while let Some((_, actions)) = rx.recv().await {
                let _ = observed.send(actions);
            }
        });
        let adapters = Adapters {
            observer: Arc::new(observe::Observer::new(
                mpsc::channel(1).0,
                executor.active.clone(),
            )),
            executor,
            effects,
            worker,
            mqtt_task: tokio::spawn(std::future::pending()),
            ha_task: tokio::spawn(std::future::pending()),
        };
        for _ in 0..3 {
            adapters
                .effects
                .try_send((config.clone(), vec![Action::WakeTv]))
                .unwrap();
        }
        adapters.stop().await;
        assert_eq!(received.try_recv().unwrap(), vec![Action::WakeTv]);
        assert_eq!(received.try_recv().unwrap(), vec![Action::WakeTv]);
        assert_eq!(received.try_recv().unwrap(), vec![Action::WakeTv]);
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Clone)]
    struct Logs(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Logs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Logs {
        fn count(&self, message: &str) -> usize {
            String::from_utf8_lossy(&self.0.lock().unwrap())
                .matches(message)
                .count()
        }
    }

    async fn eventually(predicate: impl Fn() -> bool) {
        let started = Instant::now();
        while !predicate() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "writer did not converge"
            );
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn writer_limits_failure_warnings_and_retries_at_sixty_seconds_or_new_state() {
        let logs = Logs(Arc::new(Mutex::new(vec![])));
        let output = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || output.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("choregos.state.json");
        std::fs::create_dir(&path).unwrap();
        let writer = StateWriter::start(path.clone());
        writer.submit(b"first".to_vec());
        eventually(|| logs.count("cannot persist state") == 1).await;
        std::fs::remove_dir(&path).unwrap();
        tokio::time::advance(Duration::from_secs(59)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert!(!path.exists(), "writer retried before 60 seconds");
        assert_eq!(logs.count("cannot persist state"), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        eventually(|| std::fs::read(&path).is_ok_and(|bytes| bytes == b"first")).await;
        eventually(|| logs.count("state persistence recovered") == 1).await;

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        writer.submit(b"second".to_vec());
        eventually(|| logs.count("cannot persist state") == 2).await;
        std::fs::remove_dir(&path).unwrap();
        writer.submit(b"superseded".to_vec());
        writer.submit(b"newest".to_vec());
        eventually(|| std::fs::read(&path).is_ok_and(|bytes| bytes == b"newest")).await;
        writer.flush().await;
        assert_eq!(logs.count("cannot persist state"), 2);
        assert_eq!(logs.count("state persistence recovered"), 2);
    }

    #[tokio::test]
    async fn identity_expiry_keeps_exactly_thirty_days_but_drops_older_confirmations() {
        let wall: DateTime<Utc> = "2026-10-25T12:00:00Z".parse().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("choregos.state.json");
        let identities = [0, 1]
            .into_iter()
            .map(|seconds| LearnedIdentity {
                la: 4 + seconds as u8,
                physical: Some(0x2100 + seconds as u16 * 0x100),
                vendor: Some(0x0010fa),
                osd: Some("Streamer".into()),
                device_type: Some(4),
                confirmed_at: wall
                    - chrono::Duration::days(30)
                    - chrono::Duration::seconds(seconds),
            })
            .collect();
        let saved = PersistedState {
            version: 1,
            next_decision_id: 1,
            identities,
            decisions: vec![],
        };
        tokio::fs::write(&path, serde_json::to_vec(&saved).unwrap())
            .await
            .unwrap();
        let restored = PersistedState::load(&path, wall).await.unwrap();
        assert_eq!(restored.identities.len(), 1);
        assert_eq!(restored.identities[0].la, 4);
    }

    #[tokio::test]
    async fn v2_state_without_drift_loads_the_existing_decision_ring() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("choregos.state.json");
        let wall = DateTime::<Utc>::UNIX_EPOCH;
        let state = serde_json::json!({
            "version": 2, "next_decision_id": 2, "identities": [],
            "decisions": [{
                "id": 1, "parent": null, "trigger": {"kind":"service","name":"started"},
                "timestamp": wall, "role": null, "from": null, "to": null,
                "reason": "service_started", "actions": [], "would": false,
                "expectations": [], "verdict": "none"
            }]
        });
        tokio::fs::write(&path, serde_json::to_vec(&state).unwrap())
            .await
            .unwrap();
        let loaded = PersistedState::load(&path, wall).await.unwrap();
        assert_eq!(loaded.version, 2);
        assert_eq!(loaded.next_decision_id, 2);
        assert_eq!(loaded.decisions.len(), 1);
        assert_eq!(loaded.decisions[0].reason, "service_started");
        assert_eq!(loaded.decisions[0].drift, None);
        assert_eq!(loaded.decisions[0].identity, None);
    }

    #[tokio::test]
    async fn v1_migration_is_durable_and_restart_continues_the_counter() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("choregos.state.json");
        let wall = Utc::now();
        let row = serde_json::json!({
            "timestamp": wall, "role": null, "from": null, "to": null,
            "reason": "command_set_mode", "actions": [], "would": false
        });
        tokio::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "version": 1, "identities": [], "decisions": [row.clone(), row]
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        let migrated = PersistedState::load(&path, wall).await.unwrap();
        assert_eq!(migrated.version, 2);
        assert_eq!(
            migrated
                .decisions
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(migrated.next_decision_id, 3);
        assert!(migrated.decisions.iter().all(|row| row.parent.is_none()
            && row.trigger
                == crate::action::Trigger::Service {
                    name: crate::action::ServiceKind::Migrated
                }));
        let disk: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
        assert_eq!(disk["version"], 2);
        assert_eq!(disk["next_decision_id"], 3);
        let rows = disk["decisions"].as_array().unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row["id"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [1, 2]
        );
        for row in rows {
            assert_eq!(
                row["trigger"],
                serde_json::json!({"kind":"service","name":"migrated"})
            );
            assert_eq!(row.get("parent"), Some(&serde_json::Value::Null));
        }

        // Read the actual replacement file, then restart using its persisted counter.
        let restarted = PersistedState::load(&path, wall).await.unwrap();
        assert_eq!(restarted.version, 2);
        let config = Config::parse(include_str!("../../choregos.example.toml")).unwrap();
        let now = Instant::now();
        let mut engine = Engine::new(
            config.clone(),
            now,
            restarted.identities,
            restarted.next_decision_id,
        );
        engine.handle(Event::ServiceStarted, now, wall);
        assert_eq!(engine.decisions[0].id, 3);
        let mut ring: VecDeque<_> = restarted.decisions.into();
        ring.push_back(DecisionView {
            id: engine.decisions[0].id,
            parent: None,
            trigger: engine.decisions[0].trigger.clone(),
            timestamp: wall,
            role: None,
            from: None,
            to: None,
            reason: "service_started".into(),
            actions: vec![],
            would: false,
            expectations: vec![],
            verdict: crate::action::Verdict::None,
            drift: None,
            identity: None,
        });
        let saved = PersistedState::capture(&engine, &ring);
        persist_bytes(&path, &serde_json::to_vec(&saved).unwrap())
            .await
            .unwrap();
        let next_restart = PersistedState::load(&path, wall).await.unwrap();
        let mut engine = Engine::new(
            config,
            now,
            next_restart.identities,
            next_restart.next_decision_id,
        );
        engine.handle(Event::Command(Command::SetMode(Mode::Active)), now, wall);
        assert_eq!(engine.decisions[0].id, 4);
    }

    #[tokio::test]
    async fn state_counter_recovers_from_stale_values_and_rejects_exhaustion() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("choregos.state.json");
        let wall = Utc::now();
        let row = serde_json::json!({
            "id": 42, "timestamp": wall, "parent": null,
            "trigger": {"kind":"service","name":"started"},
            "role": null, "from": null, "to": null, "reason": "service_started",
            "actions": [], "would": false
        });
        for (next, ring_id, expected) in [
            (1, 42, Some(43)),
            (50, 42, Some(50)),
            (u64::MAX / 2 - 1, 42, Some(u64::MAX / 2 - 1)),
            (u64::MAX / 2, 42, None),
            (1, u64::MAX / 2 - 1, None),
            (u64::MAX - 1, 42, None),
            (u64::MAX, 42, None),
            (1, u64::MAX, None),
        ] {
            let mut row = row.clone();
            row["id"] = serde_json::json!(ring_id);
            let state = serde_json::json!({
                "version": 2, "next_decision_id": next, "identities": [], "decisions": [row]
            });
            tokio::fs::write(&path, serde_json::to_vec(&state).unwrap())
                .await
                .unwrap();
            let loaded = PersistedState::load(&path, wall).await;
            assert_eq!(loaded.map(|state| state.next_decision_id), expected);
        }
    }
}

#[cfg(test)]
mod trace_reload_tests {
    #[test]
    fn bare_config_path_uses_current_directory_for_trace_files() {
        let state_path =
            std::path::Path::new("choregos.toml").with_file_name("choregos.state.json");
        assert_eq!(
            super::state_directory(&state_path),
            std::path::Path::new(".")
        );
        assert_eq!(
            super::state_directory(&state_path).join("cec-bus.2026-10-30.jsonl"),
            std::path::Path::new("./cec-bus.2026-10-30.jsonl")
        );
    }

    #[test]
    fn trace_ha_attributes_exclude_media_tokens_and_viewing_history() {
        let attrs = serde_json::from_value(serde_json::json!({
            "source": "Streamer", "entity_picture": "/api/media_player_proxy?token=test-secret",
            "media_title": "Private title", "app_name": "Private app", "volume_level": 0.5,
        }))
        .unwrap();
        assert_eq!(
            super::trace_ha_attrs(&attrs),
            serde_json::json!({"source":"Streamer"})
        );
        assert_eq!(
            super::trace_ha_attrs(&Default::default()),
            serde_json::json!({})
        );
    }

    #[test]
    fn trace_retention_is_live_reloadable() {
        let current =
            crate::config::Config::parse(include_str!("../../choregos.example.toml")).unwrap();
        let mut changed = current.clone();
        changed.trace.keep_days = 0;
        assert!(super::validate_reload(&changed, &current).is_ok());
    }
}
