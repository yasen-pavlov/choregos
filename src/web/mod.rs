//! Authenticated web UI: axum router, sessions, CSRF, and htmx-driven pages.

mod auth;
mod routes;
mod session_store;
mod view;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::{
    Router,
    extract::{OriginalUri, Request},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use tower_http::trace::TraceLayer;
use tower_sessions::{
    Expiry, SessionManagerLayer,
    cookie::{SameSite, time::Duration},
};

use self::session_store::BoundedStore;
use crate::{config::Secret, state::AppState};

pub(crate) const HTMX_JS: &str = "htmx-2.0.11.min.js";
pub(crate) const HTMX_SSE_JS: &str = "htmx-ext-sse-2.2.4.min.js";
/// The one hand-written script, loaded on Recorder pages only; bump the suffix on change.
pub(crate) const RECORDER_JS: &str = "recorder-2.js";
pub(crate) const STYLESHEET: &str = "choregos.css";

const API_PREFIX: &str = "/api/v1";
const API_STATE: &str = "/api/v1/state";
const API_PRESS: &str = "/api/v1/press";
const API_SHOW: &str = "/api/v1/show";
const SESSION_COOKIE: &str = "choregos_session";
const SESSION_IDLE_DAYS: i64 = 7;
const ANONYMOUS_IDLE_MINUTES: i64 = 15;
/// Upper bound on stored sessions; anonymous ones are evicted first when it is reached.
const MAX_SESSIONS: usize = 1024;
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; \
     img-src 'self' data:; frame-ancestors 'none'; form-action 'self'; base-uri 'none'";

/// Shared handler state: the core-owned application state plus resolved login settings.
#[derive(Clone)]
pub(crate) struct WebState {
    pub(crate) app: AppState,
    pub(crate) auth: Arc<auth::Auth>,
}

pub fn router(state: AppState) -> Router {
    let auth = Arc::new(auth::Auth::new(state.auth()));
    // Saving on every request makes the expiry a true inactivity timeout and refreshes the
    // cookie; the store keeps anonymous sessions (login form, pending OIDC) much shorter.
    let store = BoundedStore::new(
        MAX_SESSIONS,
        auth::USER_KEY,
        Duration::minutes(ANONYMOUS_IDLE_MINUTES),
    );
    let sessions = SessionManagerLayer::new(store)
        .with_name(SESSION_COOKIE)
        .with_secure(auth.secure_cookies())
        .with_http_only(true)
        .with_same_site(SameSite::Lax)
        .with_always_save(true)
        .with_expiry(Expiry::OnInactivity(Duration::days(SESSION_IDLE_DAYS)))
        .with_signed(auth::session_key(state.auth().session_secret.expose()));
    let web = WebState {
        app: state.clone(),
        auth,
    };

    let protected = Router::new()
        .route("/", get(routes::cockpit::page))
        .route("/p/cockpit", get(routes::cockpit::partial))
        .route("/p/status", get(routes::chrome::status))
        .route("/p/bridge", get(routes::chrome::bridge))
        .route("/recorder", get(routes::recorder::page))
        .route("/p/recorder", get(routes::recorder::rows))
        .route("/recorder/glossary", get(routes::recorder::glossary))
        .route("/recorder/live", get(routes::live::page))
        .route("/recorder/live/events", get(routes::live::events))
        .route("/recorder/timeline", get(routes::timeline::page))
        .route("/p/timeline", get(routes::timeline::block))
        .route(
            "/p/timeline/window.json",
            get(routes::timeline::window_json),
        )
        .route("/p/timeline/select/{id}", get(routes::timeline::selected))
        .route("/recorder/{id}", get(routes::recorder::detail))
        .route("/p/window/{id}", get(routes::recorder::window))
        .route("/devices", get(routes::devices::page))
        .route("/p/devices", get(routes::devices::partial))
        .route("/devices/out/{name}", get(routes::devices::output))
        .route("/devices/la/{la}", get(routes::devices::entry))
        .route("/devices/{role}", get(routes::devices::role))
        .route("/config", get(routes::config::page))
        .route("/p/config/{section}", get(routes::config::partial))
        .route("/config/validate", post(routes::config::validate))
        .route("/config/preview", post(routes::config::preview))
        .route("/config/save", post(routes::config::save))
        .route("/actions/mode", post(routes::actions::mode))
        .route("/actions/all-off", post(routes::actions::all_off))
        .route("/actions/resync", post(routes::actions::resync))
        .route("/actions/identify/{la}", post(routes::actions::identify))
        .route("/actions/forget/{la}", post(routes::actions::forget))
        .route("/actions/takeover/{role}", post(routes::actions::takeover))
        .route("/actions/standby/{role}", post(routes::actions::standby))
        .route("/actions/send-raw", post(routes::actions::send_raw))
        .route_layer(middleware::from_fn(auth::require_login));
    let public = Router::new()
        .route("/login", get(auth::login_page))
        .route(
            "/login/local",
            get(auth::local_form).post(auth::local_submit),
        )
        .route("/login/oidc", get(auth::oidc_start))
        .route("/auth/callback", get(auth::oidc_callback))
        .route("/logout", post(auth::logout));
    let session_routes = protected
        .merge(public)
        .layer(middleware::from_fn(auth::require_csrf))
        .layer(sessions)
        .with_state(web);

    let mut app = Router::new()
        .route("/healthz", get(routes::healthz))
        .route("/static/{file}", get(routes::asset))
        .with_state(state.clone())
        .merge(session_routes);
    // Without a token the group does not exist, so its paths are unknown paths like any other.
    if let Some(token) = state.auth().api_token.clone() {
        app = app.nest_service(API_PREFIX, machine_api(state, token));
    }
    app.layer(middleware::from_fn(security_headers)).layer(
        // No query strings: they carry OIDC authorization codes.
        TraceLayer::new_for_http().make_span_with(|request: &Request| {
            tracing::info_span!(
                "http",
                method = %request.method(),
                path = %logged_path(request.uri().path()),
            )
        }),
    )
}

/// The token-protected JSON routes, outside the session and CSRF layers. They sit behind a
/// router that has nothing but the bearer check, so a refusal is decided before path and
/// method are looked at and cannot tell which routes exist.
/// Nest this as a service: merging it would replace the app's own fallback.
fn machine_api(state: AppState, token: Secret) -> Router {
    let routes = Router::new()
        .route(API_STATE, get(routes::api::state))
        .route(API_PRESS, post(routes::api::press))
        .route(API_SHOW, post(routes::api::show))
        .fallback(routes::api::not_found)
        .method_not_allowed_fallback(routes::api::method_not_allowed)
        .with_state(state);
    Router::new()
        .fallback_service(routes)
        .layer(middleware::map_request(restore_uri))
        .layer(middleware::from_fn_with_state(token, auth::require_bearer))
        .layer(middleware::map_response(no_store))
}

/// Undoes the prefix stripping of the nesting, which also swallows a doubled slash: the
/// routes must match the path exactly as it was requested.
async fn restore_uri(OriginalUri(uri): OriginalUri, mut request: Request) -> Request {
    *request.uri_mut() = uri;
    request
}

async fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The path as the request log shows it. A machine client may put its token in the path by
/// mistake, and mistype the prefix as well, so of anything that looks like an API path only
/// the known routes are named.
fn logged_path(path: &str) -> &str {
    match path.strip_prefix(API_PREFIX) {
        _ if [API_STATE, API_PRESS, API_SHOW].contains(&path) => path,
        Some(rest) if rest.is_empty() || rest.starts_with('/') => "/api/v1/*",
        _ if resembles_api_path(path) => "/api/*",
        _ => path,
    }
}

/// Whether the path starts with `/api/` once percent-decoded, lower-cased and with repeated
/// slashes collapsed. For logging only; routing is literal.
fn resembles_api_path(path: &str) -> bool {
    let hex = |byte: u8| char::from(byte).to_digit(16);
    let mut rest = path.as_bytes();
    let decoded = std::iter::from_fn(|| {
        let (&first, tail) = rest.split_first()?;
        if let (b'%', [high, low, after @ ..]) = (first, tail)
            && let (Some(high), Some(low)) = (hex(*high), hex(*low))
        {
            rest = after;
            return u8::try_from(high * 16 + low).ok();
        }
        rest = tail;
        Some(first)
    });
    let mut previous = 0;
    decoded
        .filter(|&byte| std::mem::replace(&mut previous, byte) != b'/' || byte != b'/')
        .map(|byte| byte.to_ascii_lowercase())
        .take(b"/api/".len())
        .eq(*b"/api/")
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    response
}

/// Handler failure. Server-side causes are logged; clients only see a generic message.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WebError {
    #[error("template rendering failed: {0}")]
    Render(#[from] askama::Error),
    #[error("session store failed: {0}")]
    Session(#[from] tower_sessions::session::Error),
    #[error("not authenticated")]
    Unauthenticated,
    #[error("{0}")]
    BadRequest(String),
    #[error("not found")]
    NotFound,
    /// The configuration file could not be read through the runtime.
    #[error("configuration file unavailable: {0}")]
    ConfigFile(#[from] crate::config::ConfigError),
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::ConfigFile(crate::config::ConfigError::Unavailable) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::Render(_) | Self::Session(_) | Self::ConfigFile(_) => {
                tracing::error!(error = %self, "web request failed");
                return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
            }
            Self::Unauthenticated => StatusCode::UNAUTHORIZED,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::NotFound => StatusCode::NOT_FOUND,
        };
        (status, self.to_string()).into_response()
    }
}

pub(crate) fn render(template: &impl askama::Template) -> Result<Html<String>, WebError> {
    Ok(Html(template.render()?))
}
