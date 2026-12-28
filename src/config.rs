//! Configuration parsing, validation, and environment-only secrets.

use std::{collections::HashSet, fmt, net::Ipv4Addr, path::Path};

use serde::{Deserialize, Serialize};

use crate::state::Mode;

const API_TOKEN_ENV: &str = "CHOREGOS_API_TOKEN";

#[derive(Clone, Default)]
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read configuration: {0}")]
    Io(#[from] std::io::Error),
    // Do not echo TOML source: rejected input could contain inline secrets.
    #[error("invalid TOML configuration")]
    Parse,
    #[error("invalid configuration: {0}")]
    Validation(String),
    #[error("required environment secret is missing or empty: {0}")]
    MissingSecret(String),
    #[error("cannot serialize configuration")]
    Serialize(#[from] toml::ser::Error),
    #[error("runtime is not available")]
    Unavailable,
    #[error("the configuration file changed since it was read")]
    Changed,
}

#[derive(Clone, Debug, Default)]
pub struct Secrets {
    pub mqtt_password: Secret,
    pub ha_token: Secret,
    pub session_secret: Secret,
    pub api_token: Option<Secret>,
    pub oidc_client_secret: Secret,
    pub local_password: Secret,
    pub tv_http_token: Option<Secret>,
    pub tv_webos_key: Option<Secret>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub mode: Mode,
    pub mqtt: MqttConfig,
    pub bridge: BridgeConfig,
    #[serde(default)]
    pub trace: TraceConfig,
    pub home_assistant: HomeAssistantConfig,
    pub tv: TvConfig,
    pub receiver: ReceiverConfig,
    pub presets: PresetsConfig,
    pub sonos: SonosConfig,
    pub timing: TimingConfig,
    #[serde(default)]
    pub verify: VerifyConfig,
    pub fake_tv: FakeTvConfig,
    pub device: Vec<DeviceConfig>,
    pub web: WebConfig,
    #[serde(skip)]
    pub secrets: Secrets,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MqttConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub client_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BridgeConfig {
    Tasmota { topic: String, logical_address: u8 },
    Aether { node: String, logical_address: u8 },
}

impl BridgeConfig {
    pub fn logical_address(&self) -> u8 {
        match self {
            Self::Tasmota {
                logical_address, ..
            }
            | Self::Aether {
                logical_address, ..
            } => *logical_address,
        }
    }
    pub fn name(&self) -> &str {
        match self {
            Self::Tasmota { topic, .. } => topic,
            Self::Aether { node, .. } => node,
        }
    }
    pub fn max_raw_bytes(&self) -> usize {
        match self {
            Self::Tasmota { .. } => 14,
            Self::Aether { .. } => 15,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TraceConfig {
    pub keep_days: u32,
}

impl Default for TraceConfig {
    fn default() -> Self {
        Self { keep_days: 30 }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HomeAssistantConfig {
    pub url: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TvConfig {
    pub entity: String,
    pub wake: WakeConfig,
    #[serde(default)]
    pub off: TvOffConfig,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WakeConfig {
    Wol {
        mac: String,
        broadcast: Ipv4Addr,
        port: u16,
    },
    Http {
        url: String,
        header: String,
        token_env: String,
    },
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[serde(from = "StrictTvOffConfig")]
pub enum TvOffConfig {
    #[default]
    Ha,
    Webos {
        host: String,
        #[serde(default = "default_webos_port")]
        port: u16,
        key_env: String,
    },
}

// Serde ignores unknown fields for internally tagged unit variants, even with
// deny_unknown_fields. A struct-shaped HA wire variant keeps both kinds strict.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StrictTvOffConfig {
    Ha {},
    Webos {
        host: String,
        #[serde(default = "default_webos_port")]
        port: u16,
        key_env: String,
    },
}

impl From<StrictTvOffConfig> for TvOffConfig {
    fn from(value: StrictTvOffConfig) -> Self {
        match value {
            StrictTvOffConfig::Ha {} => Self::Ha,
            StrictTvOffConfig::Webos {
                host,
                port,
                key_env,
            } => Self::Webos {
                host,
                port,
                key_env,
            },
        }
    }
}

fn default_webos_port() -> u16 {
    3001
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiverConfig {
    pub entity: String,
    pub select_source: bool,
    #[serde(default)]
    pub observe: Option<ReceiverObserveConfig>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReceiverObserveConfig {
    Denon {
        host: String,
        #[serde(default = "default_receiver_port")]
        port: u16,
    },
}

fn default_receiver_port() -> u16 {
    8080
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PresetsConfig {
    pub timezone: String,
    pub slot: Vec<PresetSlot>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PresetSlot {
    pub from: String,
    pub to: String,
    pub script: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SonosConfig {
    pub entity: String,
    pub mute_switch: String,
    pub volume_from: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TimingConfig {
    pub off_delay_s: u64,
    pub takeover_settle_ms: u64,
    #[serde(default = "default_standby_retries")]
    pub standby_retries: u8,
    pub presence_poll_s: u64,
    pub presence_misses: u32,
    pub identify_retry_s: u64,
}

fn default_standby_retries() -> u8 {
    3
}

#[derive(Clone, Debug, Serialize)]
pub struct VerifyConfig {
    pub tv_poll_ms: u64,
    pub tv_window_s: u64,
    pub tv_idle_poll_s: u64,
    pub receiver_poll_ms: u64,
    pub receiver_window_s: u64,
    pub receiver_idle_poll_s: u64,
    pub probe_poll_ms: u64,
    pub probe_window_s: u64,
    pub tv_s: u64,
    pub receiver_s: u64,
    pub receiver_off_s: u64,
    pub speakers_s: u64,
    pub source_s: u64,
    pub drift_grace_s: u64,
}

impl<'de> Deserialize<'de> for VerifyConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Keep omission distinct from an explicit window: legacy power deadlines
        // may exceed the calibrated window, but explicit undersized windows fail validation.
        #[derive(Default, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        struct Input {
            tv_poll_ms: Option<u64>,
            tv_window_s: Option<u64>,
            tv_idle_poll_s: Option<u64>,
            receiver_poll_ms: Option<u64>,
            receiver_window_s: Option<u64>,
            receiver_idle_poll_s: Option<u64>,
            probe_poll_ms: Option<u64>,
            probe_window_s: Option<u64>,
            tv_s: Option<u64>,
            receiver_s: Option<u64>,
            receiver_off_s: Option<u64>,
            speakers_s: Option<u64>,
            source_s: Option<u64>,
            drift_grace_s: Option<u64>,
        }
        let input = Input::deserialize(deserializer)?;
        let defaults = Self::default();
        let receiver_s = input.receiver_s.unwrap_or(defaults.receiver_s);
        let receiver_off_s = input.receiver_off_s.unwrap_or(defaults.receiver_off_s);
        Ok(Self {
            tv_poll_ms: input.tv_poll_ms.unwrap_or(defaults.tv_poll_ms),
            tv_window_s: input.tv_window_s.unwrap_or(defaults.tv_window_s),
            tv_idle_poll_s: input.tv_idle_poll_s.unwrap_or(defaults.tv_idle_poll_s),
            receiver_poll_ms: input.receiver_poll_ms.unwrap_or(defaults.receiver_poll_ms),
            receiver_window_s: input.receiver_window_s.unwrap_or(
                defaults
                    .receiver_window_s
                    .max(receiver_s)
                    .max(receiver_off_s),
            ),
            receiver_idle_poll_s: input
                .receiver_idle_poll_s
                .unwrap_or(defaults.receiver_idle_poll_s),
            probe_poll_ms: input.probe_poll_ms.unwrap_or(defaults.probe_poll_ms),
            probe_window_s: input.probe_window_s.unwrap_or(defaults.probe_window_s),
            tv_s: input.tv_s.unwrap_or(defaults.tv_s),
            receiver_s,
            receiver_off_s,
            speakers_s: input.speakers_s.unwrap_or(defaults.speakers_s),
            source_s: input.source_s.unwrap_or(defaults.source_s),
            drift_grace_s: input.drift_grace_s.unwrap_or(defaults.drift_grace_s),
        })
    }
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            tv_poll_ms: 2000,
            tv_window_s: 45,
            tv_idle_poll_s: 15,
            receiver_poll_ms: 1000,
            receiver_window_s: 15,
            receiver_idle_poll_s: 15,
            probe_poll_ms: 2000,
            probe_window_s: 45,
            tv_s: 45,
            receiver_s: 5,
            receiver_off_s: 10,
            speakers_s: 5,
            source_s: 10,
            drift_grace_s: 30,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProbeConfig {
    Ps5 {
        host: String,
        #[serde(default = "default_probe_port")]
        port: u16,
        #[serde(default = "default_probe_idle")]
        idle_poll_s: u64,
        #[serde(default)]
        start_wake: StartWake,
        #[serde(default = "default_probe_boot")]
        boot_s: u64,
        #[serde(default = "default_probe_rest")]
        rest_s: u64,
        #[serde(default)]
        standby_off_s: u64,
    },
}

fn default_probe_port() -> u16 {
    9302
}

fn default_probe_idle() -> u64 {
    2
}

fn default_probe_boot() -> u64 {
    30
}

fn default_probe_rest() -> u64 {
    30
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StartWake {
    #[default]
    Off,
    Would,
    Act,
}

impl ProbeConfig {
    fn validate_timing(&self) -> Result<(), ConfigError> {
        if !(1..=60).contains(&self.idle_poll_s()) {
            return invalid("probe idle_poll_s must be in 1..=60 seconds");
        }
        if !(5..=120).contains(&self.boot_s()) {
            return invalid("probe boot_s must be in 5..=120 seconds");
        }
        if !(5..=300).contains(&self.rest_s()) {
            return invalid("probe rest_s must be in 5..=300 seconds");
        }
        if self.standby_off_s() != 0 && !(10..=600).contains(&self.standby_off_s()) {
            return invalid("probe standby_off_s must be 0 (disabled) or in 10..=600 seconds");
        }
        Ok(())
    }

    pub fn start_wake(&self) -> StartWake {
        match self {
            Self::Ps5 { start_wake, .. } => *start_wake,
        }
    }

    pub fn boot_s(&self) -> u64 {
        match self {
            Self::Ps5 { boot_s, .. } => *boot_s,
        }
    }

    pub fn rest_s(&self) -> u64 {
        match self {
            Self::Ps5 { rest_s, .. } => *rest_s,
        }
    }

    pub fn standby_off_s(&self) -> u64 {
        match self {
            Self::Ps5 { standby_off_s, .. } => *standby_off_s,
        }
    }

    pub fn idle_poll_s(&self) -> u64 {
        match self {
            Self::Ps5 { idle_poll_s, .. } => *idle_poll_s,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FakeTvConfig {
    #[serde(default = "default_true")]
    pub replies: bool,
    pub power_status: String,
    pub cec_version: String,
    pub osd_name: String,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceConfig {
    pub role: String,
    pub name: String,
    pub kind: DeviceKind,
    #[serde(rename = "match")]
    pub matches: MatchConfig,
    pub source: String,
    pub on: Vec<PowerEvent>,
    pub off: Vec<PowerEvent>,
    pub takeover: Takeover,
    #[serde(default = "default_true")]
    pub verify_standby: bool,
    pub media_player: Option<String>,
    pub presence: Presence,
    pub probe: Option<ProbeConfig>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    Playback,
    Recording,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MatchConfig {
    pub osd: Option<String>,
    pub vendor: Option<String>,
    pub physical: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PowerEvent {
    ImageViewOn,
    TextViewOn,
    ActiveSource,
    PowerOn,
    Standby,
    InactiveSource,
    PowerStandby,
    ReportPhysicalAddress,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Takeover {
    CecStandby,
    CecPauseStandby,
    HaMediaStop,
    None,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Presence {
    Events,
    Poll,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebConfig {
    pub bind: std::net::SocketAddr,
    pub public_url: String,
    pub oidc: OidcConfig,
    pub local_login: LocalLoginConfig,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OidcConfig {
    pub issuer: String,
    pub client_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalLoginConfig {
    pub username: String,
}

pub fn load(path: impl AsRef<Path>) -> Result<(Config, String), ConfigError> {
    let text = std::fs::read_to_string(path)?;
    let mut config = Config::parse(&text)?;
    config.resolve_secrets(|name| match std::env::var(name) {
        Ok(value) => Some(value),
        // An invalid byte sequence is present, not unset. Its replacement
        // character fails the same ASCII check as any other non-ASCII token.
        Err(std::env::VarError::NotUnicode(value)) if name == API_TOKEN_ENV => {
            Some(value.to_string_lossy().into_owned())
        }
        Err(_) => None,
    })?;
    Ok((config, text))
}

impl Config {
    /// Parse and validate without reading the environment (used by config editing).
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(text).map_err(|_| ConfigError::Parse)?;
        config.validate()?;
        Ok(config)
    }

    pub fn resolve_secrets(
        &mut self,
        mut lookup: impl FnMut(&str) -> Option<String>,
    ) -> Result<(), ConfigError> {
        let mut required = |name: &str| {
            lookup(name)
                .filter(|value| !value.is_empty())
                .map(Secret)
                .ok_or_else(|| ConfigError::MissingSecret(name.to_owned()))
        };
        let secrets = Secrets {
            mqtt_password: required("CHOREGOS_MQTT_PASSWORD")?,
            ha_token: required("CHOREGOS_HA_TOKEN")?,
            session_secret: required("CHOREGOS_SESSION_SECRET")?,
            oidc_client_secret: required("CHOREGOS_OIDC_CLIENT_SECRET")?,
            local_password: required("CHOREGOS_LOCAL_PASSWORD")?,
            tv_http_token: match &self.tv.wake {
                WakeConfig::Http { token_env, .. } => Some(required(token_env)?),
                WakeConfig::Wol { .. } => None,
            },
            tv_webos_key: match &self.tv.off {
                TvOffConfig::Webos { key_env, .. } => Some(required(key_env)?),
                TvOffConfig::Ha => None,
            },
            api_token: lookup(API_TOKEN_ENV)
                .filter(|value| !value.is_empty())
                .map(Secret),
        };
        if secrets.session_secret.expose().len() < 32 {
            return invalid("CHOREGOS_SESSION_SECRET must contain at least 32 bytes");
        }
        if let Some(token) = &secrets.api_token {
            let value = token.expose();
            if value.len() < 32 || !value.bytes().all(|byte| matches!(byte, b'!'..=b'~')) {
                return invalid("CHOREGOS_API_TOKEN must contain at least 32 visible ASCII bytes");
            }
        }
        self.secrets = secrets;
        Ok(())
    }

    pub fn redacted_text(&self) -> Result<String, ConfigError> {
        let mut text = toml::to_string_pretty(self)?;
        text.push_str("\n# Environment secrets (resolved values are never serialized):\n");
        for name in [
            "CHOREGOS_MQTT_PASSWORD",
            "CHOREGOS_HA_TOKEN",
            "CHOREGOS_SESSION_SECRET",
            API_TOKEN_ENV,
            "CHOREGOS_OIDC_CLIENT_SECRET",
            "CHOREGOS_LOCAL_PASSWORD",
        ] {
            text.push_str(&format!("# {name} = [REDACTED]\n"));
        }
        if let WakeConfig::Http { .. } = self.tv.wake {
            text.push_str("# TV HTTP token = [REDACTED]\n");
        }
        if let TvOffConfig::Webos { .. } = self.tv.off {
            text.push_str("# TV webOS key = [REDACTED]\n");
        }
        Ok(text)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        self.validate_devices()?;
        self.validate_timing()?;
        self.validate_fake_tv()?;
        self.validate_verify()?;
        if let Some(ReceiverObserveConfig::Denon { host, port }) = &self.receiver.observe {
            validate_host_port(host, *port)?;
        }
        if self.trace.keep_days > 365 {
            return invalid("trace keep_days must be in 0..=365");
        }
        if self.bridge.logical_address() > 14 {
            return invalid("bridge logical address must be in 0..=14");
        }
        match &self.bridge {
            BridgeConfig::Tasmota { topic, .. } if topic.trim().is_empty() => {
                return invalid("bridge topic must not be empty");
            }
            BridgeConfig::Aether { node, .. }
                if node.is_empty()
                    || node.len() > 16
                    || !node
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') =>
            {
                return invalid("bridge node must match [a-z0-9-]{1,16}");
            }
            _ => {}
        }
        if let WakeConfig::Wol { mac, .. } = &self.tv.wake {
            parse_mac(mac)?;
        }
        if let TvOffConfig::Webos { host, port, .. } = &self.tv.off {
            validate_host_port(host, *port)?;
        }
        self.validate_presets()
    }

    fn validate_verify(&self) -> Result<(), ConfigError> {
        for (name, value, min, max, unit) in [
            ("tv_poll_ms", self.verify.tv_poll_ms, 500, 10000, "ms"),
            ("tv_window_s", self.verify.tv_window_s, 5, 300, "seconds"),
            (
                "tv_idle_poll_s",
                self.verify.tv_idle_poll_s,
                5,
                120,
                "seconds",
            ),
            (
                "receiver_poll_ms",
                self.verify.receiver_poll_ms,
                500,
                10000,
                "ms",
            ),
            (
                "receiver_window_s",
                self.verify.receiver_window_s,
                5,
                300,
                "seconds",
            ),
            (
                "receiver_idle_poll_s",
                self.verify.receiver_idle_poll_s,
                5,
                120,
                "seconds",
            ),
            ("probe_poll_ms", self.verify.probe_poll_ms, 500, 10000, "ms"),
            (
                "probe_window_s",
                self.verify.probe_window_s,
                5,
                300,
                "seconds",
            ),
            (
                "drift_grace_s",
                self.verify.drift_grace_s,
                5,
                600,
                "seconds",
            ),
        ] {
            if !(min..=max).contains(&value) {
                return invalid(&format!("verify {name} must be in {min}..={max} {unit}"));
            }
        }
        if [
            self.verify.tv_s,
            self.verify.receiver_s,
            self.verify.receiver_off_s,
            self.verify.speakers_s,
            self.verify.source_s,
        ]
        .into_iter()
        .any(|seconds| !(1..=300).contains(&seconds))
        {
            return invalid("verify expectation deadlines must be in 1..=300 seconds");
        }
        if self.verify.tv_window_s < self.verify.tv_s {
            return invalid("verify tv_window_s must be >= tv_s");
        }
        if self.verify.receiver_window_s < self.verify.receiver_s.max(self.verify.receiver_off_s) {
            return invalid("verify receiver_window_s must be >= max(receiver_s, receiver_off_s)");
        }
        Ok(())
    }

    fn validate_devices(&self) -> Result<(), ConfigError> {
        let mut roles = HashSet::new();
        let mut sources = HashSet::new();
        for device in &self.device {
            if device.role.is_empty() || !roles.insert(device.role.as_str()) {
                return invalid("device roles must be nonempty and unique");
            }
            if !device
                .role
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
                || [
                    "bridge",
                    "bridge_signal",
                    "bridge_link_count",
                    "bridge_uptime",
                    "drift",
                    "mode",
                    "conflicts",
                    "active_source",
                    "all_off",
                    "last_decision",
                ]
                .contains(&device.role.as_str())
            {
                return invalid(
                    "device roles must use [a-z0-9_]+ and cannot use reserved entity names",
                );
            }
            if device.source.is_empty() || !sources.insert(device.source.as_str()) {
                return invalid("device sources must be nonempty and unique");
            }
            device.validate_matching_and_policy()?;
            if let Some(ProbeConfig::Ps5 { host, port, .. }) = &device.probe
                && (host.trim().is_empty()
                    || host.contains('/')
                    || host.chars().any(char::is_whitespace)
                    || host.parse::<std::net::IpAddr>().is_err() && host.contains([':', '[', ']'])
                    || *port == 0)
            {
                return invalid(
                    "probe host must be a hostname or IP without a path or port, and port must be nonzero",
                );
            }
        }
        Ok(())
    }

    fn validate_timing(&self) -> Result<(), ConfigError> {
        if self.timing.presence_poll_s == 0
            || self.timing.presence_misses == 0
            || self.timing.identify_retry_s == 0
        {
            return invalid(
                "presence_poll_s, presence_misses and identify_retry_s must be positive",
            );
        }
        if self.timing.standby_retries > 10 {
            return invalid("standby_retries must be at most 10");
        }
        Ok(())
    }

    fn validate_fake_tv(&self) -> Result<(), ConfigError> {
        if self.fake_tv.power_status != "always_on" || self.fake_tv.cec_version != "1.4" {
            return invalid("fake_tv supports only always_on power and CEC version 1.4");
        }
        if self.fake_tv.osd_name.is_empty()
            || self.fake_tv.osd_name.len() > 14
            || !self.fake_tv.osd_name.is_ascii()
        {
            return invalid("fake_tv.osd_name must contain 1–14 ASCII bytes");
        }
        Ok(())
    }

    fn validate_presets(&self) -> Result<(), ConfigError> {
        if self.presets.timezone.parse::<chrono_tz::Tz>().is_err() {
            return invalid("presets timezone must be an IANA timezone");
        }
        let mut intervals = self
            .presets
            .slot
            .iter()
            .map(|slot| Ok((parse_time(&slot.from, false)?, parse_time(&slot.to, true)?)))
            .collect::<Result<Vec<_>, ConfigError>>()?;
        intervals.sort_unstable();
        let mut cursor = 0;
        for (from, to) in intervals {
            if from != cursor || to <= from {
                return invalid("preset slots must cover 24 hours without gaps or overlap");
            }
            cursor = to;
        }
        if cursor != 24 * 60 {
            return invalid("preset slots must cover 24 hours without gaps or overlap");
        }
        Ok(())
    }
}

impl DeviceConfig {
    fn validate_matching_and_policy(&self) -> Result<(), ConfigError> {
        let rule = &self.matches;
        if rule.osd.as_ref().is_none_or(|osd| osd.trim().is_empty())
            && rule.vendor.is_none()
            && rule.physical.is_none()
        {
            return invalid("each device requires at least one nonempty match key");
        }
        if let Some(vendor) = &rule.vendor
            && (vendor.len() != 6 || !vendor.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return invalid("vendor must be exactly six hexadecimal digits");
        }
        if let Some(physical) = &rule.physical {
            parse_physical(physical)?;
        }
        if self.presence == Presence::Poll && self.kind != DeviceKind::Playback {
            return invalid("poll presence requires playback kind");
        }
        if self.takeover == Takeover::HaMediaStop && self.media_player.is_none() {
            return invalid("ha_media_stop takeover requires media_player");
        }
        if !self.verify_standby
            && matches!(
                self.takeover,
                Takeover::CecStandby | Takeover::CecPauseStandby
            )
            && self.on.contains(&PowerEvent::PowerOn)
        {
            return invalid(
                "CEC takeover with verify_standby = false requires removing power_on from on events: the stop/query reply could wake the role",
            );
        }
        if let Some(probe) = &self.probe {
            probe.validate_timing()?;
        }
        Ok(())
    }
}

fn invalid<T>(message: &str) -> Result<T, ConfigError> {
    Err(ConfigError::Validation(message.to_owned()))
}

fn parse_time(value: &str, allow_end: bool) -> Result<u16, ConfigError> {
    let bytes = value.as_bytes();
    if bytes.len() != 5
        || bytes[2] != b':'
        || ![bytes[0], bytes[1], bytes[3], bytes[4]]
            .iter()
            .all(u8::is_ascii_digit)
    {
        return invalid("preset times must use HH:MM");
    }
    let hours = u16::from(bytes[0] - b'0') * 10 + u16::from(bytes[1] - b'0');
    let minutes = u16::from(bytes[3] - b'0') * 10 + u16::from(bytes[4] - b'0');
    if minutes >= 60 || hours > 24 || (hours == 24 && (!allow_end || minutes != 0)) {
        return invalid("preset times must be within 00:00..24:00");
    }
    Ok(hours * 60 + minutes)
}

pub fn parse_mac(value: &str) -> Result<[u8; 6], ConfigError> {
    let mut mac = [0; 6];
    let mut parts = value.split(':');
    for byte in &mut mac {
        let Some(part) = parts.next() else {
            return invalid("MAC must contain six colon-separated hex octets");
        };
        if part.len() != 2 || !part.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return invalid("MAC must contain six colon-separated hex octets");
        }
        *byte = u8::from_str_radix(part, 16)
            .map_err(|_| ConfigError::Validation("invalid MAC octet".to_owned()))?;
    }
    if parts.next().is_some() {
        return invalid("MAC must contain six colon-separated hex octets");
    }
    Ok(mac)
}

pub fn parse_physical(value: &str) -> Result<u16, ConfigError> {
    let mut parts = value.split('.');
    let mut address = 0;
    for _ in 0..4 {
        let Some(part) = parts.next().filter(|part| part.len() == 1) else {
            return invalid("physical address must contain four dotted hexadecimal digits");
        };
        let digit = u16::from_str_radix(part, 16)
            .map_err(|_| ConfigError::Validation("invalid physical address digit".to_owned()))?;
        address = (address << 4) | digit;
    }
    if parts.next().is_some() {
        return invalid("physical address must contain four dotted hexadecimal digits");
    }
    Ok(address)
}

fn validate_host_port(host: &str, port: u16) -> Result<(), ConfigError> {
    let bracketed_ipv6 = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .is_some_and(|s| s.parse::<std::net::Ipv6Addr>().is_ok());
    if host.is_empty()
        || (!bracketed_ipv6
            && !host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')))
    {
        return invalid(
            "observation host must contain only [A-Za-z0-9._-] or be a bracketed IPv6 address",
        );
    }
    if port == 0 {
        return invalid("observation port must be nonzero");
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Config {
        Config::parse(include_str!("../choregos.example.toml")).expect("valid example")
    }

    #[test]
    fn machine_token_is_optional_visible_ascii_and_redacted() {
        let mut config = example();
        let dummy = format!("!{}~", "A".repeat(30));
        let resolve = |config: &mut Config, token: Option<&str>| {
            config.resolve_secrets(|name| {
                if name == API_TOKEN_ENV {
                    token.map(str::to_owned)
                } else {
                    Some("x".repeat(32))
                }
            })
        };
        for invalid in [
            dummy[..31].into(),
            format!("{dummy} "),
            format!("{dummy}\t"),
            format!("{dummy}\n"),
            format!("{dummy}\x7f"),
            "é".repeat(16),
        ] {
            let error = resolve(&mut config, Some(&invalid)).unwrap_err();
            assert_eq!(
                error.to_string(),
                "invalid configuration: CHOREGOS_API_TOKEN must contain at least 32 visible ASCII bytes"
            );
        }
        resolve(&mut config, Some(&dummy)).unwrap();
        let redacted = config.redacted_text().unwrap();
        assert!(redacted.contains("# CHOREGOS_API_TOKEN = [REDACTED]"));
        let state = crate::state::AppState::new(config.clone(), String::new());
        assert_eq!(state.auth().api_token.as_ref().unwrap().expose(), dummy);
        for output in [
            redacted,
            format!("{config:?}"),
            format!("{:?}", state.auth()),
        ] {
            assert!(!output.contains(&dummy));
        }
        for token in [None, Some("")] {
            resolve(&mut config, token).unwrap();
            assert!(config.secrets.api_token.is_none());
        }
    }

    #[test]
    fn rejects_non_verifying_cec_stops_that_can_wake_on_their_own_query_reply() {
        for policy in [
            Takeover::CecStandby,
            Takeover::CecPauseStandby,
            Takeover::HaMediaStop,
            Takeover::None,
        ] {
            let mut config = example();
            let device = &mut config.device[0];
            device.takeover = policy;
            device.media_player = Some("media_player.streamer".into());
            device.verify_standby = false;
            let result = config.validate();
            if matches!(policy, Takeover::CecStandby | Takeover::CecPauseStandby) {
                assert!(matches!(
                    result,
                    Err(ConfigError::Validation(message))
                        if message.contains("verify_standby = false")
                            && message.contains("power_on")
                ));
                config.device[0].verify_standby = true;
                assert!(config.validate().is_ok());
                config.device[0].verify_standby = false;
                config.device[0]
                    .on
                    .retain(|event| *event != PowerEvent::PowerOn);
                assert!(config.validate().is_ok());
            } else {
                assert!(result.is_ok());
            }
        }
    }

    #[test]
    fn probe_configuration_checks_bounds_host_and_port() {
        for (poll, window, valid) in [
            (499, 45, false),
            (500, 5, true),
            (10000, 300, true),
            (10001, 45, false),
            (2000, 4, false),
            (2000, 301, false),
        ] {
            let mut config = example();
            config.verify.probe_poll_ms = poll;
            config.verify.probe_window_s = window;
            assert_eq!(config.validate().is_ok(), valid);
        }
        for (host, port, valid) in [
            ("console.lan", 9302, true),
            ("127.0.0.1", 9302, true),
            ("::1", 9302, true),
            ("", 9302, false),
            ("bad host", 9302, false),
            ("console.lan/path", 9302, false),
            ("console.lan:9302", 9302, false),
            ("console.lan", 0, false),
        ] {
            let mut config = example();
            config.device[0].probe = Some(ProbeConfig::Ps5 {
                host: host.into(),
                port,
                idle_poll_s: 2,
                start_wake: StartWake::Off,
                boot_s: 30,
                rest_s: 30,
                standby_off_s: 0,
            });
            assert_eq!(config.validate().is_ok(), valid);
        }
        let probe: ProbeConfig = toml::from_str("kind = \"ps5\"\nhost = \"console.lan\"").unwrap();
        assert!(matches!(probe, ProbeConfig::Ps5 { port: 9302, .. }));
    }

    #[test]
    fn direct_tv_polling_bounds_and_optional_settings_are_validated() {
        for (poll, window, valid) in [
            (499, 45, false),
            (500, 5, true),
            (10000, 300, true),
            (10001, 45, false),
            (2000, 4, false),
            (2000, 301, false),
        ] {
            let mut config = example();
            config.verify.tv_s = 1; // Bounds test is independent of the window/deadline relation.
            config.verify.tv_poll_ms = poll;
            config.verify.tv_window_s = window;
            assert_eq!(
                Config::parse(&toml::to_string(&config).unwrap()).is_ok(),
                valid
            );
        }
        // Omitted settings use defaults, not zero.
        let text = toml::to_string(&example())
            .unwrap()
            .replace("tv_window_s = 45\n", "");
        let mut config = Config::parse(&text).unwrap();
        config.verify.tv_poll_ms = 500;
        assert_eq!(config.verify.tv_window_s, 45);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn tv_idle_poll_bounds_and_legacy_config() {
        let text = toml::to_string(&example())
            .unwrap()
            .replace("tv_idle_poll_s = 15\n", "");
        let mut config = Config::parse(&text).unwrap();
        assert_eq!(config.verify.tv_idle_poll_s, 15);
        for (seconds, valid) in [(4, false), (5, true), (120, true), (121, false)] {
            config.verify.tv_idle_poll_s = seconds;
            assert_eq!(
                Config::parse(&toml::to_string(&config).unwrap()).is_ok(),
                valid
            );
        }
    }

    #[test]
    fn tv_off_defaults_to_ha_for_existing_configs() {
        let text = include_str!("../choregos.example.toml")
            .lines()
            .filter(|line| !line.starts_with("off = {"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut config = Config::parse(&text).unwrap();
        assert!(matches!(config.tv.off, TvOffConfig::Ha));
        config.resolve_secrets(|_| Some("x".repeat(32))).unwrap();
        assert!(config.secrets.tv_webos_key.is_none());
    }

    #[test]
    fn webos_requires_its_own_secret_and_redacts_it() {
        let mut config = example();
        config.tv.off = TvOffConfig::Webos {
            host: "192.168.10.20".into(),
            port: 3001,
            key_env: "CHOREGOS_TV_KEY".into(),
        };
        for missing in [None, Some(String::new())] {
            let error = config
                .resolve_secrets(|name| {
                    if name == "CHOREGOS_TV_KEY" {
                        missing.clone()
                    } else {
                        Some("x".repeat(32))
                    }
                })
                .unwrap_err();
            assert!(matches!(error, ConfigError::MissingSecret(name) if name == "CHOREGOS_TV_KEY"));
        }
        let sentinel = "test-only-webos-credential-not-a-real-key";
        config.resolve_secrets(|_| Some(sentinel.into())).unwrap();
        assert_eq!(
            config.secrets.tv_webos_key.as_ref().unwrap().expose(),
            sentinel
        );
        let text = config.redacted_text().unwrap();
        let line = text
            .lines()
            .find(|line| line.starts_with("# TV webOS key"))
            .unwrap();
        assert_eq!(line, "# TV webOS key = [REDACTED]");
        assert!(!text.contains(sentinel));
        assert!(!format!("{config:?}").contains(sentinel));
        println!("{line}");
    }

    #[test]
    fn webos_defaults_tls_port_and_rejects_empty_host_or_unknown_fields() {
        let mut config = example();
        config.tv.off = TvOffConfig::Ha;
        let text = toml::to_string(&config).unwrap().replace(
            "kind = \"ha\"",
            "kind = \"webos\"\nhost = \"tv.example.com\"\nkey_env = \"CHOREGOS_TV_KEY\"",
        );
        assert!(matches!(
            Config::parse(&text).unwrap().tv.off,
            TvOffConfig::Webos { port: 3001, .. }
        ));
        assert!(Config::parse(&text.replace("tv.example.com", "  ")).is_err());
        assert!(Config::parse(&text.replace("tv.example.com", "tv.example.com/path")).is_err());
        assert!(Config::parse(&text.replace("tv.example.com", "tv.example.com:3001")).is_err());
        assert!(Config::parse(&text.replace("tv.example.com", "bad host")).is_err());
        assert!(
            Config::parse(&text.replace("kind = \"webos\"", "kind = \"webos\"\nport = 0")).is_err()
        );
        assert!(Config::parse(&text.replace("tv.example.com", "2001:db8::1")).is_err());
        assert!(Config::parse(&text.replace("tv.example.com", "[2001:db8::1]")).is_ok());
        assert!(
            Config::parse(&text.replace("kind = \"webos\"", "kind = \"webos\"\nunknown = true"))
                .is_err()
        );
        assert!(Config::parse(&text.replace("kind = \"webos\"", "kind = \"ha\"")).is_err());
    }

    #[test]
    fn standby_retries_are_bounded_and_can_be_disabled() {
        let mut config = example();
        for retries in [0, 10] {
            config.timing.standby_retries = retries;
            assert!(config.validate().is_ok());
        }
        for retries in [11, u8::MAX] {
            config.timing.standby_retries = retries;
            assert!(config.validate().is_err());
        }
    }

    #[test]
    fn rejects_identity_ambiguities_and_empty_matching() {
        let mut config = example();
        config.device[1].role = config.device[0].role.clone();
        assert!(config.validate().is_err());
        let mut config = example();
        config.device[1].source = config.device[0].source.clone();
        assert!(config.validate().is_err());
        let mut config = example();
        config.device[0].matches = MatchConfig {
            osd: None,
            vendor: None,
            physical: None,
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_poll_for_recording_and_bad_network_addresses() {
        let mut config = example();
        config.device[1].presence = Presence::Poll;
        assert!(config.validate().is_err());
        assert!(parse_mac("AA:BB:CC:DD:EE").is_err());
        assert!(parse_mac("AA:BB:CC:DD:EE:GG").is_err());
        assert!(parse_mac("AA:BB:CC:DD:EE:FF:00").is_err());
        assert!(parse_mac("+A:BB:CC:DD:EE:FF").is_err());
        let text = include_str!("../choregos.example.toml");
        assert!(Config::parse(&text.replace("192.168.10.255", "::1")).is_err());
        assert!(Config::parse(&text.replace("AA:BB:CC:DD:EE:FF", "bad")).is_err());
    }

    #[test]
    fn requires_exact_24_hour_coverage() {
        let mut config = example();
        config.presets.slot[0].from = "09:01".into();
        assert!(config.validate().is_err());
        config.presets.slot[0].from = "08:59".into();
        assert!(config.validate().is_err());
        config.presets.slot[0].from = "24:00".into();
        assert!(config.validate().is_err());
        config.presets.slot.clear();
        assert!(config.validate().is_err());
        assert!(parse_time("09:60", true).is_err());
        assert!(parse_time("9:00", true).is_err());
    }

    #[test]
    fn secrets_are_required_and_redacted() {
        let mut config = example();
        assert!(config.resolve_secrets(|_| None).is_err());
        assert!(config.resolve_secrets(|_| Some("short".into())).is_err());
        let sentinel = "test-only-secret-not-a-real-credential";
        config
            .resolve_secrets(|_| Some(sentinel.into()))
            .expect("dummy secrets");
        assert!(!config.redacted_text().unwrap().contains(sentinel));
        assert!(!format!("{config:?}").contains(sentinel));
        assert_eq!(config.secrets.ha_token.expose(), sentinel);
    }

    #[test]
    fn http_wake_resolves_its_own_environment_secret() {
        let mut config = example();
        config.tv.wake = WakeConfig::Http {
            url: "https://wake.example.com".into(),
            header: "Authorization".into(),
            token_env: "TEST_HTTP_TOKEN".into(),
        };
        assert!(
            config
                .resolve_secrets(|name| (name != "TEST_HTTP_TOKEN").then(|| "x".repeat(32)))
                .is_err()
        );
        config.resolve_secrets(|_| Some("x".repeat(32))).unwrap();
        assert!(config.secrets.tv_http_token.is_some());
    }

    #[test]
    fn rejects_inline_secrets_without_echoing_input() {
        let text = include_str!("../choregos.example.toml")
            .replace("[mqtt]", "[mqtt]\npassword = \"forbidden-inline-secret\"");
        let error = Config::parse(&text).unwrap_err();
        assert!(!error.to_string().contains("forbidden-inline-secret"));
        assert!(!format!("{error:?}").contains("forbidden-inline-secret"));
        assert!(std::error::Error::source(&error).is_none());
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;
    #[test]
    fn rejects_reserved_and_non_entity_role_ids() {
        for role in [
            "bridge",
            "bridge_signal",
            "bridge_link_count",
            "bridge_uptime",
            "drift",
            "mode",
            "conflicts",
            "active_source",
            "all_off",
            "last_decision",
            "TV",
            "a/b",
            "a+",
            "a#",
            "two words",
            "",
        ] {
            let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
            config.device[0].role = role.into();
            assert!(config.validate().is_err(), "accepted {role}");
        }
    }
    #[test]
    fn directed_replies_default_on_and_can_be_disabled() {
        let example = include_str!("../choregos.example.toml");
        assert!(
            Config::parse(&example.replace("replies = true", "# replies use default"))
                .unwrap()
                .fake_tv
                .replies
        );
        assert!(
            !Config::parse(&example.replace("replies = true", "replies = false"))
                .unwrap()
                .fake_tv
                .replies
        );
    }
}

#[cfg(test)]
mod trace_tests {
    use super::*;

    #[test]
    fn trace_retention_defaults_validates_boundaries_and_rejects_unknown_fields() {
        let text = include_str!("../choregos.example.toml");
        for days in [0, 30, 365] {
            assert_eq!(
                Config::parse(&text.replace("keep_days = 30", &format!("keep_days = {days}")))
                    .unwrap()
                    .trace
                    .keep_days,
                days
            );
        }
        for days in ["366", "-1", "4294967296"] {
            assert!(
                Config::parse(&text.replace("keep_days = 30", &format!("keep_days = {days}")))
                    .is_err()
            );
        }
        assert!(Config::parse(&text.replace("keep_days = 30", "unknown = 30")).is_err());
        let mut config: toml::Value = toml::from_str(text).unwrap();
        config.as_table_mut().unwrap().remove("trace");
        assert_eq!(
            Config::parse(&toml::to_string(&config).unwrap())
                .unwrap()
                .trace
                .keep_days,
            30
        );
    }
}

#[cfg(test)]
mod bridge_tests {
    use super::*;

    #[test]
    fn bridge_kind_is_required_and_each_variant_has_strict_fields_and_limits() {
        let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
        let text = toml::to_string(&config).unwrap();
        assert!(Config::parse(&text.replace("kind = \"tasmota\"\n", "")).is_err());
        assert_eq!(config.bridge.max_raw_bytes(), 14);
        for node in [
            "cec_bridge",
            "",
            "Upper",
            "has/slash",
            "space node",
            "12345678901234567",
            "é",
        ] {
            // Nodes intentionally use hyphens, unlike role IDs, which allow underscores.
            config.bridge = BridgeConfig::Aether {
                node: node.into(),
                logical_address: 0,
            };
            assert!(
                Config::parse(&toml::to_string(&config).unwrap()).is_err(),
                "{node}"
            );
        }
        for node in ["cec-bridge", "a", "0123456789abcdef"] {
            config.bridge = BridgeConfig::Aether {
                node: node.into(),
                logical_address: 14,
            };
            let parsed = Config::parse(&toml::to_string(&config).unwrap()).unwrap();
            assert_eq!(parsed.bridge, config.bridge);
            assert_eq!(parsed.bridge.max_raw_bytes(), 15);
            assert_eq!(parsed.bridge.logical_address(), 14);
        }
        for bridge in [
            BridgeConfig::Aether {
                node: "cec-bridge".into(),
                logical_address: 15,
            },
            BridgeConfig::Tasmota {
                topic: "".into(),
                logical_address: 0,
            },
            BridgeConfig::Tasmota {
                topic: "cec".into(),
                logical_address: 15,
            },
        ] {
            config.bridge = bridge;
            assert!(config.validate().is_err());
        }
        assert!(
            toml::from_str::<BridgeConfig>(
                "kind='aether'\nnode='cec'\nlogical_address=0\ntopic='extra'"
            )
            .is_err()
        );
        assert!(
            toml::from_str::<BridgeConfig>(
                "kind='tasmota'\ntopic='cec'\nlogical_address=0\nnode='extra'"
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod receiver_observation_tests {
    use super::*;

    #[test]
    fn action_windows_cover_all_power_expectation_deadlines() {
        let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
        config.verify.tv_window_s = config.verify.tv_s - 1;
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("tv_window_s must be >= tv_s")
        );
        config.verify.tv_window_s = config.verify.tv_s;
        assert!(config.validate().is_ok());
        config.verify.receiver_window_s = config.verify.receiver_off_s - 1;
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("receiver_window_s must be >= max(receiver_s, receiver_off_s)")
        );
        config.verify.receiver_window_s = config.verify.receiver_off_s;
        assert!(config.validate().is_ok());
        config.verify.receiver_s = config.verify.receiver_window_s + 1;
        assert!(
            config.validate().is_err(),
            "on deadline also constrains the window"
        );
    }

    #[test]
    fn receiver_observation_rejects_non_host_endpoints() {
        let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
        for (host, port, valid) in [
            ("", 8080, false),
            ("http://receiver.example", 8080, false),
            ("receiver.example/path", 8080, false),
            ("bad host", 8080, false),
            ("receiver.example:8080", 8080, false),
            ("receiver.example?query", 8080, false),
            ("receiver.example#fragment", 8080, false),
            ("user@receiver.example", 8080, false),
            ("receiver.example", 0, false),
            ("2001:db8::1", 8080, false),
            ("[2001:db8::1]", 8080, true),
            ("receiver.example", 8080, true),
            ("[not-ipv6]", 8080, false),
        ] {
            config.receiver.observe = Some(ReceiverObserveConfig::Denon {
                host: host.into(),
                port,
            });
            assert_eq!(config.validate().is_ok(), valid, "{host}:{port}");
        }
    }

    #[test]
    fn optional_receiver_observation_and_polling_bounds() {
        let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
        assert!(config.receiver.observe.is_none());
        let observe: ReceiverObserveConfig =
            toml::from_str("kind='denon'\nhost='receiver.example'").unwrap();
        assert!(matches!(
            observe,
            ReceiverObserveConfig::Denon { port: 8080, .. }
        ));
        config.receiver.observe = Some(observe);
        assert!(config.validate().is_ok());
        config.receiver.observe = Some(ReceiverObserveConfig::Denon {
            host: " ".into(),
            port: 8080,
        });
        assert!(config.validate().is_err());
        config.receiver.observe = None;
        assert_eq!(
            (
                config.verify.receiver_poll_ms,
                config.verify.receiver_window_s,
                config.verify.receiver_idle_poll_s
            ),
            (1000, 15, 15)
        );
        config.verify.receiver_s = 1;
        config.verify.receiver_off_s = 1;
        for (poll, window, idle, valid) in [
            (499, 30, 15, false),
            (500, 5, 5, true),
            (10000, 300, 120, true),
            (10001, 30, 15, false),
            (1000, 4, 15, false),
            (1000, 301, 15, false),
            (1000, 30, 4, false),
            (1000, 30, 121, false),
        ] {
            config.verify.receiver_poll_ms = poll;
            config.verify.receiver_window_s = window;
            config.verify.receiver_idle_poll_s = idle;
            assert_eq!(
                Config::parse(&toml::to_string(&config).unwrap()).is_ok(),
                valid
            );
        }
    }
}

#[cfg(test)]
mod console_start_tests {
    use super::*;

    #[test]
    fn probe_start_policy_parses_old_files_and_validates_bounds_and_placement() {
        let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
        let old: ProbeConfig = toml::from_str("kind='ps5'\nhost='console.example'").unwrap();
        assert_eq!(
            (old.idle_poll_s(), old.boot_s(), old.start_wake()),
            (2, 30, StartWake::Off)
        );
        for (idle, boot, valid) in [
            (1, 5, true),
            (60, 120, true),
            (0, 30, false),
            (61, 30, false),
            (2, 4, false),
            (2, 121, false),
        ] {
            config.device[0].probe = Some(ProbeConfig::Ps5 {
                host: "console.example".into(),
                port: 9302,
                idle_poll_s: idle,
                start_wake: StartWake::Act,
                boot_s: boot,
                rest_s: 30,
                standby_off_s: 0,
            });
            assert_eq!(
                Config::parse(&toml::to_string(&config).unwrap()).is_ok(),
                valid
            );
        }
        // Boot timing is independent of the action-window poll interval.
        config.verify.probe_poll_ms = 10000;
        config.device[0].probe = Some(
            toml::from_str("kind='ps5'\nhost='console.example'\nboot_s=5\nstart_wake='would'")
                .unwrap(),
        );
        assert!(config.validate().is_ok());
        for suffix in ["start_wake='maybe'", "unknown=1"] {
            assert!(
                toml::from_str::<ProbeConfig>(&format!(
                    "kind='ps5'\nhost='console.example'\n{suffix}"
                ))
                .is_err()
            );
        }
        let text = include_str!("../choregos.example.toml").replace(
            "role = \"streamer\"",
            "start_wake = \"act\"\nrole = \"streamer\"",
        );
        assert!(
            Config::parse(&text).is_err(),
            "a start policy outside probe is rejected"
        );
    }

    #[test]
    fn probe_standby_off_accepts_legacy_files_and_validates_opt_in_bounds() {
        let old = "kind='ps5'\nhost='console.example'";
        let mut config = Config::parse(include_str!("../choregos.example.toml")).unwrap();
        config.device[0].probe = Some(toml::from_str(old).unwrap());
        assert!(config.validate().is_ok(), "old probe files remain valid");
        assert_eq!(config.device[0].probe.as_ref().unwrap().standby_off_s(), 0);
        for (seconds, valid) in [
            (0, true),
            (1, false),
            (9, false),
            (10, true),
            (60, true),
            (600, true),
            (601, false),
        ] {
            config.device[0].probe =
                Some(toml::from_str(&format!("{old}\nstandby_off_s={seconds}")).unwrap());
            let result = Config::parse(&toml::to_string(&config).unwrap());
            assert_eq!(result.is_ok(), valid, "standby_off_s={seconds}");
            if let Err(error) = result {
                assert!(error.to_string().contains("probe standby_off_s"));
            }
        }
    }

    #[test]
    fn calibrated_defaults_keep_legacy_explicit_values_valid() {
        let mut document: toml::Value =
            toml::from_str(include_str!("../choregos.example.toml")).unwrap();
        document["timing"]
            .as_table_mut()
            .unwrap()
            .remove("standby_retries");
        for key in ["receiver_s", "receiver_off_s", "receiver_window_s"] {
            document["verify"].as_table_mut().unwrap().remove(key);
        }
        let defaults = Config::parse(&toml::to_string(&document).unwrap()).unwrap();
        assert_eq!(
            (
                defaults.verify.receiver_s,
                defaults.verify.receiver_off_s,
                defaults.verify.receiver_window_s,
                defaults.timing.standby_retries,
            ),
            (5, 10, 15, 3)
        );
        document["timing"]
            .as_table_mut()
            .unwrap()
            .insert("standby_retries".into(), 2.into());
        for (key, value) in [
            ("receiver_s", 10),
            ("receiver_off_s", 20),
            ("receiver_window_s", 30),
        ] {
            document["verify"]
                .as_table_mut()
                .unwrap()
                .insert(key.into(), value.into());
        }
        let legacy = Config::parse(&toml::to_string(&document).unwrap()).unwrap();
        assert_eq!(
            (
                legacy.verify.receiver_s,
                legacy.verify.receiver_off_s,
                legacy.verify.receiver_window_s,
                legacy.timing.standby_retries,
            ),
            (10, 20, 30, 2)
        );
        document["verify"]
            .as_table_mut()
            .unwrap()
            .remove("receiver_window_s");
        document["verify"]
            .as_table_mut()
            .unwrap()
            .remove("receiver_s");
        let partial = Config::parse(&toml::to_string(&document).unwrap()).unwrap();
        assert_eq!(
            (
                partial.verify.receiver_s,
                partial.verify.receiver_off_s,
                partial.verify.receiver_window_s,
            ),
            (5, 20, 20)
        );
        document["verify"]
            .as_table_mut()
            .unwrap()
            .insert("receiver_s".into(), 10.into());
        for (receiver_s, receiver_off_s, expected_window) in
            [(10, 20, 20), (25, 20, 25), (5, 10, 15)]
        {
            document["verify"]["receiver_s"] = receiver_s.into();
            document["verify"]["receiver_off_s"] = receiver_off_s.into();
            let partial = Config::parse(&toml::to_string(&document).unwrap()).unwrap();
            assert_eq!(partial.verify.receiver_window_s, expected_window);
        }
        document["verify"]["receiver_off_s"] = 20.into();
        document["verify"]
            .as_table_mut()
            .unwrap()
            .insert("receiver_window_s".into(), 15.into());
        assert!(
            Config::parse(&toml::to_string(&document).unwrap()).is_err(),
            "an explicitly undersized window must not be silently expanded"
        );
    }
}
