//! JSON API for a machine client: the room's state, one key press on the active source and
//! putting an awake role on the TV.
//!
//! `auth::require_bearer` guards the whole group before anything here runs. Every refusal is
//! an `ApiError`, so it has the same JSON shape, and no message quotes the request.

use axum::{
    Json,
    body::Bytes,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};

use crate::{
    state::{AppState, Mode, PressError, PressResult, ProbeReading, ShowError, ShowResult},
    web::view,
};

/// Largest accepted request body in bytes.
const MAX_BODY: usize = 1024;

#[derive(Serialize)]
pub(crate) struct ApiState {
    mode: Mode,
    warming: bool,
    bridge_online: bool,
    active_role: Option<String>,
    roles: Vec<ApiRole>,
}

#[derive(Serialize)]
struct ApiRole {
    role: String,
    name: String,
    power: &'static str,
    logical_address: Option<u8>,
}

pub(crate) async fn state(State(app): State<AppState>) -> Json<ApiState> {
    let snapshot = app.snapshot();
    Json(ApiState {
        mode: snapshot.mode,
        warming: snapshot.warming,
        bridge_online: snapshot.bridge_online,
        active_role: snapshot.active_role,
        roles: snapshot
            .roles
            .into_iter()
            .map(|role| ApiRole {
                power: view::role_power(&role.power),
                role: role.role,
                name: role.name,
                logical_address: role.logical_address,
            })
            .collect(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PressRequest {
    key: String,
    #[serde(default, deserialize_with = "present_string")]
    role: Option<String>,
}

/// A `role` that is there must be a string: `null` is refused, not read as "any active role".
fn present_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

pub(crate) async fn press(
    State(app): State<AppState>,
    request: Request,
) -> Result<Json<PressResult>, ApiError> {
    let PressRequest { key, role } = read_object(
        request,
        "The body must be a JSON object with a string key, an optional string role and nothing else.",
    )
    .await?;
    Ok(Json(app.press_key(&key, role.as_deref()).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShowRequest {
    role: String,
}

pub(crate) async fn show(
    State(app): State<AppState>,
    request: Request,
) -> Result<Json<ShowResult>, ApiError> {
    const SHAPE: &str =
        "The body must be a JSON object with a non-empty string role and nothing else.";
    let ShowRequest { role } = read_object(request, SHAPE).await?;
    if role.is_empty() {
        return Err(ApiError::BadRequest(SHAPE));
    }
    Ok(Json(app.show(&role).await?))
}

/// The body rules every POST shares: JSON content type, size limit, one object. `shape` is
/// the refusal of a body that is not the object `T` describes.
async fn read_object<T: DeserializeOwned>(
    request: Request,
    shape: &'static str,
) -> Result<T, ApiError> {
    if !is_json(request.headers()) {
        return Err(ApiError::BadRequest(
            "There must be exactly one valid Content-Type, application/json.",
        ));
    }
    let body = axum::body::to_bytes(request.into_body(), MAX_BODY)
        .await
        .map_err(|_| {
            ApiError::BadRequest("The body could not be read or is larger than 1024 bytes.")
        })?;
    parse(&body).ok_or(ApiError::BadRequest(shape))
}

/// Exactly one `Content-Type`: `application/json` with well-formed parameters, if any.
fn is_json(headers: &HeaderMap) -> bool {
    const JSON: &str = "application/json";
    let mut values = headers.get_all(header::CONTENT_TYPE).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return false;
    };
    value
        .to_str()
        .ok()
        .and_then(|value| value.split_at_checked(JSON.len()))
        .is_some_and(|(essence, parameters)| {
            essence.eq_ignore_ascii_case(JSON) && are_parameters(parameters)
        })
}

/// RFC 9110 `*( OWS ";" OWS [ token "=" ( token / quoted-string ) ] )`.
fn are_parameters(mut rest: &str) -> bool {
    const OWS: [char; 2] = [' ', '\t'];
    loop {
        rest = rest.trim_start_matches(OWS);
        if rest.is_empty() {
            return true;
        }
        let Some(parameter) = rest.strip_prefix(';') else {
            return false;
        };
        rest = parameter.trim_start_matches(OWS);
        if rest.is_empty() || rest.starts_with(';') {
            continue;
        }
        let Some(after) = strip_token(rest)
            .and_then(|rest| rest.strip_prefix('='))
            .and_then(|value| match value.strip_prefix('"') {
                Some(quoted) => strip_quoted(quoted),
                None => strip_token(value),
            })
        else {
            return false;
        };
        rest = after;
    }
}

/// What follows a non-empty RFC 9110 token.
fn strip_token(text: &str) -> Option<&str> {
    let rest = text
        .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c));
    (rest.len() < text.len()).then_some(rest)
}

/// What follows the closing quote of a quoted string whose opening quote is already gone.
fn strip_quoted(text: &str) -> Option<&str> {
    let mut chars = text.chars();
    loop {
        match chars.next()? {
            '"' => return Some(chars.as_str()),
            '\\' => {
                chars.next()?;
            }
            _ => {}
        }
    }
}

fn parse<T: DeserializeOwned>(body: &Bytes) -> Option<T> {
    // Serde also reads a struct from an array of its field values; only an object is allowed.
    if !body.trim_ascii_start().starts_with(b"{") {
        return None;
    }
    serde_json::from_slice(body).ok()
}

pub(crate) async fn not_found() -> ApiError {
    ApiError::NotFound
}

pub(crate) async fn method_not_allowed() -> ApiError {
    ApiError::MethodNotAllowed
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ApiError {
    #[error("A valid bearer token is required.")]
    Unauthorized,
    #[error("There is no such API path.")]
    NotFound,
    #[error("This API path does not support the request method.")]
    MethodNotAllowed,
    #[error("{0}")]
    BadRequest(&'static str),
    #[error(transparent)]
    Press(#[from] PressError),
    #[error(transparent)]
    Show(#[from] ShowError),
}

#[derive(Serialize)]
struct ErrorBody {
    error: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe: Option<ProbeReading>,
    #[serde(flatten)]
    frames: Option<PressResult>,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, error) = match &self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            Self::NotFound => (StatusCode::NOT_FOUND, "not_found"),
            Self::MethodNotAllowed => (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed"),
            Self::BadRequest(_) | Self::Press(PressError::BadRequest) => {
                (StatusCode::BAD_REQUEST, "bad_request")
            }
            Self::Show(ShowError::UnknownRole) => (StatusCode::NOT_FOUND, "unknown_role"),
            Self::Press(PressError::Unavailable) | Self::Show(ShowError::Unavailable) => {
                (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
            }
            Self::Press(PressError::Unsupported) | Self::Show(ShowError::Unsupported) => {
                (StatusCode::CONFLICT, "unsupported")
            }
            Self::Press(PressError::Shadow) | Self::Show(ShowError::Shadow) => {
                (StatusCode::CONFLICT, "shadow")
            }
            Self::Press(PressError::NotReady) | Self::Show(ShowError::NotReady) => {
                (StatusCode::CONFLICT, "not_ready")
            }
            Self::Press(PressError::NoActiveSource) => (StatusCode::CONFLICT, "no_active_source"),
            Self::Press(PressError::NotActive { .. }) => (StatusCode::CONFLICT, "not_active"),
            Self::Show(ShowError::Asleep { .. }) => (StatusCode::CONFLICT, "asleep"),
            Self::Press(PressError::Busy) | Self::Show(ShowError::Busy) => {
                (StatusCode::CONFLICT, "busy")
            }
            Self::Press(PressError::SendFailed(_)) => (StatusCode::BAD_GATEWAY, "send_failed"),
        };
        let mut body = ErrorBody {
            error,
            message: self.to_string(),
            active_role: None,
            probe: None,
            frames: None,
        };
        match self {
            Self::Press(PressError::NotActive { active_role }) => {
                body.active_role = Some(active_role);
            }
            Self::Press(PressError::SendFailed(result)) => body.frames = Some(result),
            Self::Show(ShowError::Asleep { probe }) => body.probe = Some(probe),
            _ => {}
        }
        let mut response = (status, Json(body)).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}
