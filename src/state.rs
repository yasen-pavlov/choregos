//! Stable, serializable boundary between the core and web slices.

use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::Arc,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

pub use crate::config::ConfigError;
use crate::config::{Config, Secret};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Shadow,
    Active,
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Shadow => "shadow",
            Self::Active => "active",
        })
    }
}

#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

struct Inner {
    snapshot: std::sync::RwLock<Snapshot>,
    events: broadcast::Sender<UiEvent>,
    config_text: std::sync::RwLock<String>,
    runtime: std::sync::RwLock<Option<tokio::sync::mpsc::Sender<crate::runtime::Input>>>,
    auth: AuthConfig,
    /// Where the runtime writes its daily bus traces; `None` until the runtime says so.
    trace_directory: std::sync::RwLock<Option<PathBuf>>,
}

impl AppState {
    /// Build an initially disconnected, warming state without any network I/O.
    pub fn new(config: Config, config_text: String) -> Self {
        let connections = Health {
            mqtt_connected: false,
            ha_connected: false,
            bridge_online: false,
            mode: config.mode,
        };
        let snapshot = Snapshot {
            mode: config.mode,
            warming: true,
            bridge_online: false,
            bridge_bus: None,
            bridge_telemetry: None,
            bridge_node: None,
            bridge_boot: None,
            last_frame_at: None,
            bridge_logical_address: config.bridge.logical_address(),
            bridge_max_raw_bytes: config.bridge.max_raw_bytes(),
            roles: config
                .device
                .iter()
                .map(|device| RoleView {
                    role: device.role.clone(),
                    name: device.name.clone(),
                    source: device.source.clone(),
                    power: RolePower::Off,
                    logical_address: None,
                    last_logical_address: None,
                    physical_address: None,
                    vendor: None,
                    osd: None,
                    last_event: None,
                    last_seen: None,
                    conflicted: false,
                    restored: false,
                    direct: None,
                    probe_configured: device.probe.is_some(),
                    media_player: device.media_player.clone(),
                })
                .collect(),
            bus: Vec::new(),
            ha: HaView {
                tv: HaEntityView::unknown(&config.tv.entity),
                receiver: HaEntityView::unknown(&config.receiver.entity),
                sonos: HaEntityView::unknown(&config.sonos.entity),
                media_players: config
                    .device
                    .iter()
                    .filter_map(|device| device.media_player.as_deref())
                    .map(HaEntityView::unknown)
                    .collect(),
            },
            active_role: None,
            intent: RoomIntent::default(),
            tv_direct: None,
            receiver_direct: None,
            drift: Vec::new(),
            conflicts: Vec::new(),
            off_deadline: None,
            recent_frames: VecDeque::new(),
            decisions: VecDeque::new(),
            connections,
        };
        let auth = AuthConfig {
            public_url: config.web.public_url.clone(),
            session_secret: config.secrets.session_secret.clone(),
            api_token: config.secrets.api_token.clone(),
            oidc: OidcAuthConfig {
                issuer: config.web.oidc.issuer.clone(),
                client_id: config.web.oidc.client_id.clone(),
                client_secret: config.secrets.oidc_client_secret.clone(),
            },
            local_login: LocalAuthConfig {
                username: config.web.local_login.username.clone(),
                password: config.secrets.local_password.clone(),
            },
        };
        let (events, _) = broadcast::channel(256);
        Self {
            inner: Arc::new(Inner {
                snapshot: std::sync::RwLock::new(snapshot),
                events,
                config_text: std::sync::RwLock::new(config_text),
                runtime: std::sync::RwLock::new(None),
                auth,
                trace_directory: std::sync::RwLock::new(None),
            }),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.inner
            .snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn bridge_max_raw_bytes(&self) -> usize {
        self.inner
            .snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .bridge_max_raw_bytes
    }

    pub fn subscribe(&self) -> broadcast::Receiver<UiEvent> {
        self.inner.events.subscribe()
    }

    pub async fn command(&self, cmd: Command) -> Result<(), CommandError> {
        let sender = self
            .inner
            .runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or(CommandError::Unavailable)?;
        let (reply, result) = tokio::sync::oneshot::channel();
        sender
            .send(crate::runtime::Input::Request(
                crate::runtime::Request::Command(cmd, Some(reply)),
            ))
            .await
            .map_err(|_| CommandError::Unavailable)?;
        result.await.map_err(|_| CommandError::Unavailable)?
    }

    /// Does not authenticate the caller. Dropping the future does not cancel a taken request.
    pub async fn show(&self, role: &str) -> Result<ShowResult, ShowError> {
        use crate::runtime::{Input, Request, ShowReply};
        use tokio::{sync::oneshot, time};

        let deadline = time::Instant::now() + std::time::Duration::from_secs(5);
        let sender = self
            .inner
            .runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(sender) = sender else {
            // Before attachment there is no engine task; the initial snapshot knows the roles.
            let snapshot = self
                .inner
                .snapshot
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            return Err(if snapshot.roles.iter().any(|entry| entry.role == role) {
                ShowError::Unavailable
            } else {
                ShowError::UnknownRole
            });
        };
        let (accepted, mut admission) = oneshot::channel();
        let (result, answer) = oneshot::channel();
        let request = Input::Request(Request::Show {
            role: role.to_owned(),
            deadline,
            reply: ShowReply { accepted, result },
        });
        let taken = time::timeout_at(deadline, async {
            sender.send(request).await.map_err(|_| ())?;
            (&mut admission).await.map_err(|_| ())
        })
        .await;
        if !matches!(taken, Ok(Ok(()))) {
            // Close before checking for a racing admission: either the engine
            // already took the request, or it can no longer take it.
            admission.close();
            if admission.try_recv().is_err() {
                return Err(ShowError::Unavailable);
            }
        }
        answer.await.map_err(|_| ShowError::Unavailable)?
    }

    /// Presses a named machine-API key on the engine's active source. If `role`
    /// is given it must still be active when the engine authorizes the press.
    /// This does not authenticate the caller. Dropping the future after dispatch
    /// does not cancel the press or its release.
    pub async fn press_key(
        &self,
        key: &str,
        role: Option<&str>,
    ) -> Result<PressResult, PressError> {
        let key = crate::cec::keys::key_by_name(key).ok_or(PressError::BadRequest)?;
        let sender = self
            .inner
            .runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or(PressError::Unavailable)?;
        let (reply, result) = tokio::sync::oneshot::channel();
        sender
            .send(crate::runtime::Input::Request(
                crate::runtime::Request::PressKey {
                    key,
                    role: role.map(str::to_owned),
                    reply,
                },
            ))
            .await
            .map_err(|_| PressError::Unavailable)?;
        result.await.map_err(|_| PressError::Unavailable)?
    }

    pub fn config_text(&self) -> String {
        self.inner
            .config_text
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The configuration file as it is on disk now, read by the runtime.
    pub async fn read_config(&self) -> Result<String, ConfigError> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.config_request(crate::runtime::Request::ReadConfig(reply))
            .await?;
        result.await.map_err(|_| ConfigError::Unavailable)?
    }

    /// Saves and applies `text` when the file still hashes to `expected`
    /// (`crate::runtime::config_hash` of the text the editor read); otherwise
    /// `ConfigError::Changed` and nothing is written.
    pub async fn save_config(&self, text: &str, expected: u64) -> Result<(), ConfigError> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.config_request(crate::runtime::Request::SaveConfig(
            text.into(),
            expected,
            reply,
        ))
        .await?;
        result.await.map_err(|_| ConfigError::Unavailable)?
    }

    async fn config_request(&self, request: crate::runtime::Request) -> Result<(), ConfigError> {
        let sender = self
            .inner
            .runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or(ConfigError::Unavailable)?;
        sender
            .send(crate::runtime::Input::Request(request))
            .await
            .map_err(|_| ConfigError::Unavailable)
    }

    pub(crate) fn attach(&self, sender: tokio::sync::mpsc::Sender<crate::runtime::Input>) {
        *self
            .inner
            .runtime
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sender);
    }

    pub(crate) fn publish(&self, snapshot: Snapshot, events: impl IntoIterator<Item = UiEvent>) {
        *self
            .inner
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        for event in events {
            let _ = self.inner.events.send(event);
        }
    }

    pub(crate) fn replace_config_text(&self, text: String) {
        *self
            .inner
            .config_text
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = text;
    }

    pub fn health(&self) -> Health {
        self.inner
            .snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .connections
            .clone()
    }

    pub fn auth(&self) -> &AuthConfig {
        &self.inner.auth
    }

    /// Records where the runtime writes its `cec-bus.<date>.jsonl` day files.
    pub fn set_trace_directory(&self, directory: PathBuf) {
        *self
            .inner
            .trace_directory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(directory);
    }

    /// The trace day-file directory, once the runtime has set it.
    pub fn trace_directory(&self) -> Option<PathBuf> {
        self.inner
            .trace_directory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub mode: Mode,
    pub warming: bool,
    pub bridge_online: bool,
    pub bridge_bus: Option<String>,
    /// Aether node that reported the current status; `None` for Tasmota and while offline.
    pub bridge_node: Option<String>,
    /// Aether boot counter of the current status; `None` for Tasmota and while offline.
    pub bridge_boot: Option<u32>,
    pub bridge_telemetry: Option<BridgeTelemetry>,
    pub last_frame_at: Option<DateTime<Utc>>,
    pub bridge_logical_address: u8,
    pub bridge_max_raw_bytes: usize,
    pub roles: Vec<RoleView>,
    pub bus: Vec<BusEntryView>,
    pub ha: HaView,
    pub active_role: Option<String>,
    pub intent: RoomIntent,
    pub tv_direct: Option<(DirectPower, DateTime<Utc>)>,
    pub receiver_direct: Option<(DirectPower, DateTime<Utc>)>,
    pub drift: Vec<crate::action::DriftDetail>,
    pub conflicts: Vec<Conflict>,
    /// When the room-off timer fires. Filled once the engine exposes its room-off deadline;
    /// `None` until then (`intent.off_at` is when the room last went off, not a deadline).
    pub off_deadline: Option<DateTime<Utc>>,
    pub recent_frames: VecDeque<FrameView>,
    pub decisions: VecDeque<DecisionView>,
    pub connections: Health,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct BridgeTelemetry {
    pub signal_dbm: i32,
    pub link_count: u32,
    pub uptime_s: u64,
    pub at: DateTime<Utc>,
    pub stale_after_s: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum UiEvent {
    Frame(FrameView),
    Decision(DecisionView),
    Verdict {
        id: u64,
        verdict: crate::action::Verdict,
        expectations: Vec<crate::action::Expectation>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Command {
    AllOff,
    Resync,
    SetMode(Mode),
    Identify(u8),
    Forget(u8),
    SendRaw { to: u8, data: Vec<u8> },
    Takeover(String),
    Show(String),
    Standby(String),
}

#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("runtime is not available")]
    Unavailable,
    #[error("invalid command: {0}")]
    Invalid(String),
    #[error("configuration error: {0}")]
    Config(#[from] ConfigError),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShowResult {
    pub role: String,
    pub result: ShowOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShowOutcome {
    Taken,
    Already,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeReading {
    Standby,
    Unreachable,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ShowError {
    #[error("The role is not configured.")]
    UnknownRole,
    #[error("The runtime or bridge is unavailable.")]
    Unavailable,
    #[error("The role has no power probe.")]
    Unsupported,
    #[error("Show requests are disabled in shadow mode.")]
    Shadow,
    #[error("The bridge is warming or resyncing, or the role has no verified address.")]
    NotReady,
    #[error("The power probe has not recently reported the role awake.")]
    Asleep { probe: ProbeReading },
    #[error("A previous show request is still settling.")]
    Busy,
}

/// Per-frame outcome. Serializes as the machine API's lower-snake-case status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PressFrameStatus {
    Ack,
    Nack,
    Busy,
    ArbLost,
    LineError,
    Rejected,
    /// The bridge did not report a correlated result within its send window.
    Timeout,
    /// This frame was skipped or was not accepted by the local send lane.
    NotSent,
}

/// Machine API response fields, also used in a `send_failed` response.
/// `released` is the outcome of the last attempt if the release was retried.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PressResult {
    pub role: String,
    pub key: &'static str,
    pub pressed: PressFrameStatus,
    pub released: PressFrameStatus,
}

/// Refusals from the machine API core, in evaluation order. The web layer
/// handles authentication and malformed JSON before calling `press_key`.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum PressError {
    /// 400 `bad_request`.
    #[error("The key name is not allowed.")]
    BadRequest,
    /// 503 `unavailable`.
    #[error("The runtime or bridge is unavailable.")]
    Unavailable,
    /// 409 `unsupported`.
    #[error("The configured bridge cannot report frame results.")]
    Unsupported,
    /// 409 `shadow`.
    #[error("Key presses are disabled in shadow mode.")]
    Shadow,
    /// 409 `not_ready`.
    #[error("The bridge is warming, resyncing, or the active source has no verified address.")]
    NotReady,
    /// 409 `no_active_source`.
    #[error("There is no active source.")]
    NoActiveSource,
    /// 409 `not_active`, with `active_role` as an extra field.
    #[error("The requested role is not the active source.")]
    NotActive { active_role: String },
    /// 409 `busy`.
    #[error("Another key press is in progress.")]
    Busy,
    /// 502 `send_failed`, with all four result fields included.
    #[error("The press or release was not acknowledged.")]
    SendFailed(PressResult),
}

#[derive(Clone, Debug, Serialize)]
pub struct Health {
    pub mqtt_connected: bool,
    pub ha_connected: bool,
    pub bridge_online: bool,
    pub mode: Mode,
}

/// Resolved authentication inputs. Never serialize these or display secrets.
#[derive(Clone, Debug)]
pub struct AuthConfig {
    pub public_url: String,
    pub session_secret: Secret,
    pub api_token: Option<Secret>,
    pub oidc: OidcAuthConfig,
    pub local_login: LocalAuthConfig,
}

#[derive(Clone, Debug)]
pub struct OidcAuthConfig {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Secret,
}

#[derive(Clone, Debug)]
pub struct LocalAuthConfig {
    pub username: String,
    /// Hash in memory at web startup; never put the original in a session.
    pub password: Secret,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RolePower {
    Off,
    On,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RoomPower {
    Unknown,
    On,
    Off,
}

impl std::fmt::Display for RoomPower {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unknown => "unknown",
            Self::On => "on",
            Self::Off => "off",
        })
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct RoomIntent {
    pub power: RoomPower,
    pub active_role: Option<String>,
    pub receiver_source: Option<String>,
    pub off_at: Option<DateTime<Utc>>,
}

impl Default for RoomIntent {
    fn default() -> Self {
        Self {
            power: RoomPower::Unknown,
            active_role: None,
            receiver_source: None,
            off_at: None,
        }
    }
}

impl RoomIntent {
    pub fn off(at: DateTime<Utc>) -> Self {
        Self {
            power: RoomPower::Off,
            active_role: None,
            receiver_source: None,
            off_at: Some(at),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DirectPower {
    On,
    Off,
    Unreachable,
}

impl std::fmt::Display for DirectPower {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::On => "on",
            Self::Off => "off",
            Self::Unreachable => "unreachable",
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConsoleState {
    Awake,
    Standby,
    Unreachable,
}

impl std::fmt::Display for ConsoleState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Awake => "awake",
            Self::Standby => "standby",
            Self::Unreachable => "unreachable",
        })
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BusPower {
    Unknown,
    On,
    Standby,
    Transition,
}

#[derive(Clone, Debug, Serialize)]
pub struct RoleView {
    pub role: String,
    pub name: String,
    pub source: String,
    pub power: RolePower,
    pub logical_address: Option<u8>,
    /// The address the role is or was last known at: its binding, else its restored entry's,
    /// else the last binding this service saw (or, after a restart, the address of its last
    /// `identity_lost` row). Display only; identity history follows the role through it.
    pub last_logical_address: Option<u8>,
    pub physical_address: Option<String>,
    pub vendor: Option<String>,
    pub osd: Option<String>,
    pub last_event: Option<String>,
    pub last_seen: Option<DateTime<Utc>>,
    pub conflicted: bool,
    /// Unbound, but an unverified bus entry restored from the state file matches the role's
    /// identity keys; it binds once the device is re-confirmed on the bus. Display only.
    pub restored: bool,
    pub direct: Option<(ConsoleState, DateTime<Utc>)>,
    pub probe_configured: bool,
    /// The device's configured Home Assistant media player, if any.
    pub media_player: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BusEntryView {
    pub logical_address: u8,
    pub physical_address: Option<String>,
    pub device_type: Option<u8>,
    pub vendor: Option<String>,
    pub osd: Option<String>,
    pub power: BusPower,
    pub last_seen: Option<DateTime<Utc>>,
    pub identified: bool,
    pub verified: bool,
    pub matched_role: Option<String>,
    /// When the last Report Physical Address confirmed this entry (kept from the state file
    /// for a restored entry until it is confirmed again).
    pub confirmed_at: Option<DateTime<Utc>>,
    /// When the next identification query for this entry is due; `None` when it needs none
    /// or the bridge is offline (no queries are sent then). Display only.
    pub next_identify_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct HaView {
    pub tv: HaEntityView,
    pub receiver: HaEntityView,
    pub sonos: HaEntityView,
    /// Includes configured Kodi/media-stop entities without installation-specific names.
    pub media_players: Vec<HaEntityView>,
}

#[derive(Clone, Debug, Serialize)]
pub struct HaEntityView {
    pub entity: String,
    pub state: String,
    pub attributes: BTreeMap<String, serde_json::Value>,
    pub last_changed: Option<DateTime<Utc>>,
}

impl HaEntityView {
    fn unknown(entity: &str) -> Self {
        Self {
            entity: entity.to_owned(),
            state: "unknown".to_owned(),
            attributes: BTreeMap::new(),
            last_changed: None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct FrameView {
    pub timestamp: DateTime<Utc>,
    pub direction: FrameDirection,
    pub from: u8,
    pub to: u8,
    pub from_name: String,
    pub to_name: String,
    pub opcode: Option<u8>,
    pub opcode_name: String,
    pub params: Vec<u8>,
    pub data: String,
    pub ack: Option<bool>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FrameDirection {
    Received,
    Sent,
    Local,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct DecisionView {
    pub id: u64,
    pub trigger: crate::action::Trigger,
    pub parent: Option<u64>,
    pub timestamp: DateTime<Utc>,
    pub role: Option<String>,
    pub from: Option<RolePower>,
    pub to: Option<RolePower>,
    pub reason: String,
    /// Full, already-redacted action descriptions; `would` marks suppressed effects.
    pub actions: Vec<String>,
    pub would: bool,
    #[serde(default)]
    pub expectations: Vec<crate::action::Expectation>,
    #[serde(default)]
    pub verdict: crate::action::Verdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift: Option<crate::action::DriftDetail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Box<crate::action::IdentityDetail>>,
}

impl DecisionView {
    /// The logical address the row's trigger names: the frame's sender, or an identify/forget
    /// command's target.
    pub fn trigger_logical_address(&self) -> Option<u8> {
        match &self.trigger {
            crate::action::Trigger::Frame { from, .. } => Some(*from),
            crate::action::Trigger::Command {
                command: Command::Identify(la) | Command::Forget(la),
            } => Some(*la),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Conflict {
    pub roles: Vec<String>,
    pub logical_addresses: Vec<u8>,
    pub reason: String,
}
