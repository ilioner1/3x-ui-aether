mod native;
use std::{
    collections::HashMap,
    fmt::Write,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{DefaultBodyLimit, Path as RoutePath, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{any, get, post},
    Form, Json, Router,
};
use hmac::{Hmac, Mac};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use sha1::Sha1;
use subtle::ConstantTimeEq;
use tower_http::services::ServeDir;
use crate::{permissions::Role, restricted_api, restricted_owner};

const COOKIE: &str = "xui_rust_preview";
const SESSION_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_SESSIONS: usize = 2048;
type HttpResult<T> = Result<T, StatusCode>;

#[derive(Clone)]
struct Preview {
    native_ui: bool,
    changes: Option<Arc<tokio::sync::Notify>>,
    database: PathBuf,
    dist: PathBuf,
    xray_binary: Option<PathBuf>,
    base: String,
    sessions: Arc<Mutex<HashMap<String, Session>>>,
    last_login: Arc<Mutex<Option<Instant>>>,
}

struct Session {
    csrf: String,
    owner: Option<(i64, i64)>,
    expires: Instant,
}

pub fn router(database: &Path, dist: &Path) -> Result<Router, Box<dyn std::error::Error>> {
    build_router(database, dist, false, None, None)
}

/// Run mutable account operations exclusively on a snapshot owned by this process.
pub struct MigrationPreview {
    pub app: Router,
    snapshot: tempfile::TempDir,
}

impl MigrationPreview {
    pub fn from_database(source: &Path, dist: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        Self::from_database_with_xray(source, dist, None)
    }

    pub fn from_database_with_xray(
        source: &Path, dist: &Path, xray_binary: Option<&Path>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let snapshot = tempfile::tempdir()?;
        let path = snapshot.path().join("x-ui.db");
        crate::migration::stage_preview_sqlite(source, &path)?;
        let app = build_router(&path, dist, true, xray_binary, None)?;
        Ok(Self { app, snapshot })
    }

    pub fn snapshot_path(&self) -> PathBuf {
        self.snapshot.path().join("x-ui.db")
    }
}

pub fn managed(
    database: &Path, dist: &Path, core: &Path, changes: Arc<tokio::sync::Notify>,
) -> Result<Router, Box<dyn std::error::Error>> {
    build_router(database, dist, true, Some(core), Some(changes))
}

fn build_router(
    database: &Path, dist: &Path, writable_snapshot: bool, xray_binary: Option<&Path>,
    changes: Option<Arc<tokio::sync::Notify>>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let database = database.canonicalize()?;
    let native_ui = changes.is_some() && dist == Path::new("-");
    let dist = if native_ui {PathBuf::new()} else {dist.canonicalize()?};
    let xray_binary = xray_binary.map(Path::canonicalize).transpose()?;
    for file in ["index.html", "login.html"] {
        if !native_ui && !dist.join(file).is_file() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "Missing existing UI build").into());
        }
    }
    let db = open_database(&database)?;
    if enabled(&db, "ldapEnable")? {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "LDAP is not supported by the preview").into());
    }
    let base = setting(&db, "webBasePath")?.unwrap_or_default();
    let path = base.trim_matches('/');
    if !path.is_empty() && path.split('/').any(|part| {
        part.is_empty() || part == "." || part == ".." ||
            !part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'~'))
    }) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Unsupported panel base path").into());
    }
    let base = if path.is_empty() { "/".to_owned() } else { format!("/{path}/") };
    let route = |suffix: &str| format!("{base}{suffix}");
    let app = Router::new()
        .route(&base, get(index))
        .route(&route("login"), post(login))
        .route(&route("logout"), post(logout))
        .route(&route("csrf-token"), get(csrf_token))
        .route(&route("getTwoFactorEnable"), post(two_factor_enabled))
        .route(&route("panel"), get(panel))
        .route(&route("panel/"), get(panel))
        .route(&route("panel/api"), any(unimplemented_api))
        .route(&route("panel/api/{*path}"), any(unimplemented_api))
        .route(&route("panel/api/clients/traffic/{email}"), get(client_traffic))
        .route(&route("panel/api/clients/list"), get(list_clients))
        .route(&route("panel/api/clients/export"), get(export_clients))
        .route(&route("panel/api/clients/get"), get(client_by_email_query))
        .route(&route("panel/api/clients/get/{email}"), get(client_by_email))
        .route(&route("panel/api/clients/get/subId/{id}"), get(client_by_subscription))
        .route(&route("panel/api/clients/get/tgId/{id}"), get(client_by_telegram))
        .route(&route("panel/api/xray/"), post(read_xray_settings))
        .route(&route("panel/api/xray/getDefaultJsonConfig"), get(read_default_xray_settings))
        .route(&route("panel/api/xray/getOutboundsTraffic"), get(read_outbound_traffic))
        .route(&route("panel/{*path}"), get(panel));
    let app = if native_ui {
        app.route(&route("native/login"), post(native::authenticate_form))
            .route(&route("native/manage"), post(native::manage)
                .layer(DefaultBodyLimit::max(2 * 1024 * 1024)))
    } else {
        app.nest_service(&route("assets"), ServeDir::new(dist.join("assets")))
        .nest_service(&route("icons"), ServeDir::new(dist.join("icons")))
    };
    let app = if path.is_empty() { app } else {
        let destination = base.clone();
        app.route(base.trim_end_matches('/'), get(move || async move { Redirect::temporary(&destination) }))
    };
    let app = if writable_snapshot {
        app.route(&route("panel/api/restricted-owners"), get(list_restricted).post(create_restricted))
            .route(&route("panel/api/restricted-owners/{id}"), post(update_restricted).delete(delete_restricted))
    } else {
        app
    };
    let app = if writable_snapshot && xray_binary.is_some() {
        app.route(&route("panel/api/xray/update"), post(update_xray_settings)
            .layer(DefaultBodyLimit::max(2 * 1024 * 1024)))
            .route(&route("panel/api/clients/add"), post(create_client))
            .route(&route("panel/api/clients/update"), post(edit_client_query))
            .route(&route("panel/api/clients/update/{email}"), post(edit_client_path))
            .route(&route("panel/api/clients/del"), post(delete_client_query))
            .route(&route("panel/api/clients/del/{email}"), post(delete_client_path))
            .route(&route("panel/api/clients/{email}/attach"), post(attach_client))
            .route(&route("panel/api/clients/{email}/detach"), post(detach_client))
    } else {
        app
    };
    let restricted = writable_snapshot.then(|| restricted_api::router(database.clone()));
    let app: Router = app.layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(Preview {
            native_ui, changes, database, dist, xray_binary, base: base.clone(), sessions: Arc::new(Mutex::new(HashMap::new())),
            last_login: Arc::new(Mutex::new(None)),
        });
    Ok(match restricted {
        Some(restricted) => app.nest(&route("restricted/api"), restricted),
        None => app,
    })
}

async fn index(State(state): State<Preview>, headers: HeaderMap) -> HttpResult<Response> {
    if logged_in(&state, &headers).await? {
        return Ok(Redirect::temporary(&format!("{}panel/", state.base)).into_response());
    }
    page(&state, &headers, "login.html").await
}

async fn panel(State(state): State<Preview>, headers: HeaderMap) -> HttpResult<Response> {
    if !logged_in(&state, &headers).await? {
        return Ok(Redirect::temporary(&state.base).into_response());
    }
    page(&state, &headers, "index.html").await
}

async fn page(state: &Preview, headers: &HeaderMap, name: &str) -> HttpResult<Response> {
    let (session, csrf, is_new) = session_or_new(state, headers)?;
    if state.native_ui {
        let page = if name == "login.html" {
            native::sign_in(&state.base, &csrf, false)
        } else {
            native::dashboard(state.clone(), &csrf).await?
        };
        let mut result = response(state, page, is_new.then_some(&session))?;
        result.headers_mut().insert("content-security-policy", HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'"));
        return Ok(result);
    }
    let path = state.dist.join(name);
    let body = tokio::task::spawn_blocking(move || std::fs::read_to_string(path))
        .await.map_err(internal)?.map_err(internal)?;
    let body = body
        .replace("src=\"/assets/", &format!("src=\"{}assets/", state.base))
        .replace("href=\"/assets/", &format!("href=\"{}assets/", state.base));
    let inject = format!(
        "<script data-cfasync=\"false\">window.X_UI_BASE_PATH=\"{}\";window.X_UI_DB_TYPE=\"sqlite\";</script>\
         <meta name=\"base-path\" content=\"{}\"><meta name=\"csrf-token\" content=\"{}\"></head>",
        state.base, state.base, csrf,
    );
    response(state, Html(body.replacen("</head>", &inject, 1)), is_new.then_some(&session))
}

async fn csrf_token(State(state): State<Preview>, headers: HeaderMap) -> HttpResult<Response> {
    let (session, csrf, is_new) = session_or_new(&state, &headers)?;
    response(&state, Json(success(csrf)), is_new.then_some(&session))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Credentials {
    username: String,
    password: String,
    #[serde(default)]
    two_factor_code: String,
}

async fn login(
    State(state): State<Preview>,
    headers: HeaderMap,
    Json(credentials): Json<Credentials>,
) -> HttpResult<Response> {
    let previous = check_csrf(&state, &headers)?;
    {
        let mut last = state.last_login.lock().map_err(internal)?;
        if last.is_some_and(|last| last.elapsed() < Duration::from_secs(1)) {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        *last = Some(Instant::now());
    }
    let path = state.database.clone();
    let auth = tokio::task::spawn_blocking(move || authenticate(&path, &credentials))
        .await.map_err(internal)??;
    let Some(owner) = auth else {
        return response(&state, Json(json!({
            "success": false, "msg": "Invalid username, password, or two-factor code", "obj": null
        })), None);
    };
    let mut sessions = state.sessions.lock().map_err(internal)?;
    if sessions.remove(&previous).is_none() {
        return Err(StatusCode::FORBIDDEN);
    }
    let session = random_token()?;
    sessions.insert(session.clone(), Session {
        csrf: random_token()?, owner: Some(owner), expires: Instant::now() + SESSION_TTL,
    });
    response(&state, Json(success(Value::Null)), Some(&session))
}

async fn logout(State(state): State<Preview>, headers: HeaderMap) -> HttpResult<Response> {
    let session = check_csrf(&state, &headers)?;
    state.sessions.lock().map_err(internal)?.remove(&session);
    let mut response = response(&state, Json(success(Value::Null)), None)?;
    response.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&format!(
        "{COOKIE}=; Path={}; Max-Age=0; HttpOnly; SameSite=Strict", state.base,
    )).map_err(internal)?);
    Ok(response)
}

async fn two_factor_enabled(State(state): State<Preview>, headers: HeaderMap) -> HttpResult<Response> {
    check_csrf(&state, &headers)?;
    let path = state.database.clone();
    let enabled = tokio::task::spawn_blocking(move || {
        enabled(&open_database(&path)?, "twoFactorEnable")
    }).await.map_err(internal)?.map_err(internal)?;
    response(&state, Json(success(enabled)), None)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct XraySettingsForm {
    xray_setting: String,
    #[serde(default)]
    outbound_test_url: String,
}

async fn update_xray_settings(
    State(state): State<Preview>, headers: HeaderMap, Form(form): Form<XraySettingsForm>,
) -> HttpResult<Response> {
    require_owner(&state, &headers, true).await?;
    let result = snapshot_db(state.clone(), true, move |db| {
        let binary = state.xray_binary.as_ref().ok_or(StatusCode::NOT_IMPLEMENTED)?;
        save_xray_settings(db, binary, form)
    }).await;
    let message = match result {
        Ok(()) => success(Value::Null),
        Err(StatusCode::UNPROCESSABLE_ENTITY) => json!({
            "success":false, "msg":"Xray rejected the settings or the snapshot uses unsupported options",
            "obj":null
        }),
        Err(error) => return Err(error),
    };
    let mut response = Json(message).into_response();
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

fn save_xray_settings(db: &mut Connection, binary: &Path, form: XraySettingsForm) -> HttpResult<()> {
    let parsed = crate::xray_settings::parse_template(&form.xray_setting)
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    let raw = serde_json::to_string(&parsed).map_err(internal)?;
    let outbound_url = form.outbound_test_url.trim();
    let outbound_url = if outbound_url.is_empty() {
        "https://www.google.com/generate_204".to_owned()
    } else {
        let parsed = url::Url::parse(outbound_url).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        if !matches!(parsed.scheme(), "http" | "https") || !parsed.has_host()
            || !parsed.username().is_empty() || parsed.password().is_some()
        {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        parsed.to_string()
    };
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(internal)?;
    for (key, value) in [("xrayTemplateConfig", &raw), ("xrayOutboundTestUrl", &outbound_url)] {
        let changed = tx.execute(
            "UPDATE settings SET value=?2 WHERE id=(SELECT id FROM settings WHERE key=?1 ORDER BY id LIMIT 1)",
            (key, value),
        ).map_err(internal)?;
        if changed == 0 {
            tx.execute("INSERT INTO settings (key, value) VALUES (?1,?2)", (key, value))
                .map_err(internal)?;
        }
    }
    let generated = crate::runtime_config::render_now(&tx)
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    let scratch = tempfile::tempdir().map_err(internal)?;
    crate::xray::check(binary, scratch.path(), "live", generated)
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    tx.commit().map_err(internal)
}

async fn read_xray_settings(State(state): State<Preview>, headers: HeaderMap) -> HttpResult<Response> {
    if !logged_in(&state, &headers).await? {
        return Err(StatusCode::UNAUTHORIZED);
    }
    check_csrf(&state, &headers)?;
    let path = state.database.clone();
    let payload = tokio::task::spawn_blocking(move || {
        let mut db = open_database(&path).map_err(internal)?;
        let settings = crate::xray_settings::read_settings(&mut db).map_err(internal)?;
        serde_json::to_string(&settings).map_err(internal)
    }).await.map_err(internal)??;
    response(&state, Json(success(payload)), None)
}

async fn read_default_xray_settings(State(state): State<Preview>, headers: HeaderMap) -> HttpResult<Response> {
    if !logged_in(&state, &headers).await? {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let template = crate::xray_settings::default_template().map_err(internal)?;
    response(&state, Json(success(template)), None)
}

async fn read_outbound_traffic(State(state): State<Preview>, headers: HeaderMap) -> HttpResult<Response> {
    if !logged_in(&state, &headers).await? {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let path = state.database.clone();
    let traffic = tokio::task::spawn_blocking(move || {
        let db = open_database(&path).map_err(internal)?;
        crate::xray_settings::read_outbound_traffic(&db).map_err(internal)
    }).await.map_err(internal)??;
    response(&state, Json(success(traffic)), None)
}

async fn list_clients(State(state): State<Preview>, headers: HeaderMap) -> HttpResult<Response> {
    if !logged_in(&state, &headers).await? {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let path = state.database.clone();
    let clients = tokio::task::spawn_blocking(move || {
        let now_ms = unix_time_millis()?;
        let mut db = open_database(&path).map_err(internal)?;
        crate::clients::list(&mut db, now_ms).map_err(internal)
    }).await.map_err(internal)??;
    response(&state, Json(success(clients)), None)
}

async fn export_clients(State(state): State<Preview>, headers: HeaderMap) -> HttpResult<Response> {
    require_owner(&state, &headers, false).await?;
    let exported = snapshot_db(state.clone(), false, |db| crate::clients::export(db).map_err(internal)).await?;
    response(&state, Json(success(exported)), None)
}

async fn create_client(
    State(state): State<Preview>, headers: HeaderMap, Json(input): Json<crate::client_write::CreateClient>,
) -> HttpResult<impl IntoResponse> {
    require_owner(&state, &headers, true).await?;
    let binary = state.xray_binary.clone().ok_or(StatusCode::NOT_IMPLEMENTED)?;
    snapshot_db(state, true, move |db| crate::client_write::create(db, &binary, input, unix_time_millis()?)).await?;
    Ok(Json(success(Value::Null)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClientEditQuery {
    #[serde(default)]
    email: String,
    inbound_ids: Option<String>,
}

async fn edit_client_query(
    State(state): State<Preview>, headers: HeaderMap, Query(query): Query<ClientEditQuery>,
    Json(input): Json<crate::client_write::EditClient>,
) -> HttpResult<Json<Value>> {
    edit_client(state, headers, query, input).await
}

async fn edit_client_path(
    State(state): State<Preview>, headers: HeaderMap, RoutePath(email): RoutePath<String>,
    Query(mut query): Query<ClientEditQuery>, Json(input): Json<crate::client_write::EditClient>,
) -> HttpResult<Json<Value>> {
    query.email = email;
    edit_client(state, headers, query, input).await
}

async fn edit_client(
    state: Preview, headers: HeaderMap, query: ClientEditQuery, input: crate::client_write::EditClient,
) -> HttpResult<Json<Value>> {
    require_owner(&state, &headers, true).await?;
    if query.inbound_ids.is_some_and(|ids| !ids.trim().is_empty()) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let binary = state.xray_binary.clone().ok_or(StatusCode::NOT_IMPLEMENTED)?;
    snapshot_db(state, true, move |db| crate::client_write::edit(db, &binary, &query.email, input, unix_time_millis()?)).await?;
    Ok(Json(success(Value::Null)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClientDeleteQuery {
    #[serde(default)]
    email: String,
    keep_traffic: Option<String>,
}

async fn delete_client_query(
    State(state): State<Preview>, headers: HeaderMap, Query(query): Query<ClientDeleteQuery>,
) -> HttpResult<Json<Value>> {
    delete_client(state, headers, query).await
}

async fn delete_client_path(
    State(state): State<Preview>, headers: HeaderMap, RoutePath(email): RoutePath<String>,
    Query(mut query): Query<ClientDeleteQuery>,
) -> HttpResult<Json<Value>> {
    query.email = email;
    delete_client(state, headers, query).await
}

async fn delete_client(
    state: Preview, headers: HeaderMap, query: ClientDeleteQuery,
) -> HttpResult<Json<Value>> {
    require_owner(&state, &headers, true).await?;
    if query.email.is_empty() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let binary = state.xray_binary.clone().ok_or(StatusCode::NOT_IMPLEMENTED)?;
    snapshot_db(state, true, move |db| {
        crate::client_write::delete(db, &binary, &query.email, query.keep_traffic.as_deref() == Some("1"))
    }).await?;
    Ok(Json(success(Value::Null)))
}

async fn attach_client(
    State(state): State<Preview>, headers: HeaderMap, RoutePath(email): RoutePath<String>,
    Json(input): Json<crate::client_write::InboundSelection>,
) -> HttpResult<Json<Value>> {
    change_client_inbounds(state, headers, email, input, true).await
}

async fn detach_client(
    State(state): State<Preview>, headers: HeaderMap, RoutePath(email): RoutePath<String>,
    Json(input): Json<crate::client_write::InboundSelection>,
) -> HttpResult<Json<Value>> {
    change_client_inbounds(state, headers, email, input, false).await
}

async fn change_client_inbounds(
    state: Preview, headers: HeaderMap, email: String, input: crate::client_write::InboundSelection, attach: bool,
) -> HttpResult<Json<Value>> {
    require_owner(&state, &headers, true).await?;
    let binary = state.xray_binary.clone().ok_or(StatusCode::NOT_IMPLEMENTED)?;
    snapshot_db(state, true, move |db| {
        crate::client_write::set_inbounds(db, &binary, &email, input, attach, unix_time_millis()?)
    }).await?;
    Ok(Json(success(Value::Null)))
}

fn unix_time_millis() -> HttpResult<i64> {
    i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).map_err(internal)?.as_millis())
        .map_err(internal)
}

#[derive(Deserialize)]
struct ClientEmailQuery {
    #[serde(default)]
    email: String,
}

async fn client_traffic(
    State(state): State<Preview>, headers: HeaderMap, RoutePath(email): RoutePath<String>,
) -> HttpResult<Response> {
    if !logged_in(&state, &headers).await? {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let path = state.database.clone();
    let stats = tokio::task::spawn_blocking(move || {
        let mut db = open_database(&path).map_err(internal)?;
        crate::clients::traffic_by_email(&mut db, &email, unix_time_millis()?).map_err(internal)
    }).await.map_err(internal)??;
    response(&state, Json(success(stats)), None)
}

async fn client_by_email_query(
    State(state): State<Preview>, headers: HeaderMap, Query(query): Query<ClientEmailQuery>,
) -> HttpResult<Response> {
    client_detail(state, headers, crate::clients::Lookup::Email(query.email)).await
}

async fn client_by_email(
    State(state): State<Preview>, headers: HeaderMap, RoutePath(email): RoutePath<String>,
) -> HttpResult<Response> {
    client_detail(state, headers, crate::clients::Lookup::Email(email)).await
}

async fn client_by_subscription(
    State(state): State<Preview>, headers: HeaderMap, RoutePath(id): RoutePath<String>,
) -> HttpResult<Response> {
    client_detail(state, headers, crate::clients::Lookup::Subscription(id)).await
}

async fn client_by_telegram(
    State(state): State<Preview>, headers: HeaderMap, RoutePath(id): RoutePath<i64>,
) -> HttpResult<Response> {
    client_detail(state, headers, crate::clients::Lookup::Telegram(id)).await
}

async fn client_detail(
    state: Preview, headers: HeaderMap, lookup: crate::clients::Lookup,
) -> HttpResult<Response> {
    if !logged_in(&state, &headers).await? {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let path = state.database.clone();
    let client = tokio::task::spawn_blocking(move || {
        let mut db = open_database(&path).map_err(internal)?;
        crate::clients::details(&mut db, lookup, unix_time_millis()?).map_err(internal)
    }).await.map_err(internal)??;
    let payload = match client {
        Some(client) => success(client),
        None => json!({"success": false, "msg": "Client not found", "obj": null}),
    };
    response(&state, Json(payload), None)
}

async fn unimplemented_api(State(state): State<Preview>, headers: HeaderMap) -> HttpResult<StatusCode> {
    if !logged_in(&state, &headers).await? {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(StatusCode::NOT_IMPLEMENTED)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RestrictedInput {
    login_slug: String,
    username: String,
    password: Option<String>,
}

async fn list_restricted(State(state): State<Preview>, headers: HeaderMap) -> HttpResult<Json<Value>> {
    require_owner(&state, &headers, false).await?;
    let base = state.base.clone();
    snapshot_db(state, false, move |db| {
        let accounts = restricted_owner::list(db, Role::Owner).map_err(internal)?;
        Ok(Json(success(accounts.into_iter().map(|account| json!({
            "id": account.id, "username": account.username, "loginSlug": account.login_slug,
            "loginPath": format!("{base}restricted/api/login/{}", account.login_slug),
        })).collect::<Vec<_>>())))
    }).await
}

async fn create_restricted(
    State(state): State<Preview>, headers: HeaderMap, Json(input): Json<RestrictedInput>,
) -> HttpResult<(StatusCode, Json<Value>)> {
    require_owner(&state, &headers, true).await?;
    let id = store_restricted(state, None, input).await?;
    Ok((StatusCode::CREATED, Json(success(json!({"id": id})))))
}

async fn update_restricted(
    State(state): State<Preview>, headers: HeaderMap, RoutePath(id): RoutePath<i64>,
    Json(input): Json<RestrictedInput>,
) -> HttpResult<Json<Value>> {
    require_owner(&state, &headers, true).await?;
    store_restricted(state, Some(id), input).await?;
    Ok(Json(success(Value::Null)))
}

async fn delete_restricted(
    State(state): State<Preview>, headers: HeaderMap, RoutePath(id): RoutePath<i64>,
) -> HttpResult<Json<Value>> {
    require_owner(&state, &headers, true).await?;
    snapshot_db(state, true, move |db| {
        restricted_owner::remove(db, Role::Owner, id).map_err(account_error)?;
        Ok(Json(success(Value::Null)))
    }).await
}

async fn store_restricted(state: Preview, id: Option<i64>, input: RestrictedInput) -> HttpResult<i64> {
    snapshot_db(state, true, move |db| {
        restricted_owner::save(db, Role::Owner, id, restricted_owner::AccountChange {
            login_slug: &input.login_slug, username: &input.username, password: input.password.as_deref(),
        }).map_err(account_error)
    }).await
}

async fn require_owner(state: &Preview, headers: &HeaderMap, csrf: bool) -> HttpResult<()> {
    if !logged_in(state, headers).await? {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if csrf {
        check_csrf(state, headers)?;
    }
    Ok(())
}

async fn snapshot_db<T: Send + 'static>(
    state: Preview,
    write: bool,
    operation: impl FnOnce(&mut Connection) -> HttpResult<T> + Send + 'static,
) -> HttpResult<T> {
    tokio::task::spawn_blocking(move || {
        let flags = if write { OpenFlags::SQLITE_OPEN_READ_WRITE } else { OpenFlags::SQLITE_OPEN_READ_ONLY };
        let mut db = Connection::open_with_flags(state.database, flags).map_err(internal)?;
        db.busy_timeout(Duration::from_secs(2)).map_err(internal)?;
        let result = operation(&mut db)?;
        if write {
            if let Some(changes) = state.changes { changes.notify_one(); }
        }
        Ok(result)
    }).await.map_err(internal)?
}

fn account_error(error: Box<dyn std::error::Error>) -> StatusCode {
    if let Some(error) = error.downcast_ref::<io::Error>() {
        return match error.kind() {
            io::ErrorKind::InvalidInput => StatusCode::UNPROCESSABLE_ENTITY,
            io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
            io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
    }
    if let Some(rusqlite::Error::SqliteFailure(error, _)) = error.downcast_ref::<rusqlite::Error>() {
        if error.code == rusqlite::ErrorCode::ConstraintViolation {
            return StatusCode::CONFLICT;
        }
    }
    StatusCode::INTERNAL_SERVER_ERROR
}

fn open_database(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

fn setting(db: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    db.query_row("SELECT value FROM settings WHERE key = ?1 ORDER BY id LIMIT 1", [key],
        |r| r.get(0)).optional()
}

fn enabled(db: &Connection, key: &str) -> rusqlite::Result<bool> {
    let value = setting(db, key)?;
    match value.as_deref() {
        None | Some("0" | "f" | "F" | "false" | "False" | "FALSE") => Ok(false),
        Some("1" | "t" | "T" | "true" | "True" | "TRUE") => Ok(true),
        Some(_) => Err(rusqlite::Error::InvalidQuery),
    }
}

fn authenticate(path: &Path, input: &Credentials) -> HttpResult<Option<(i64, i64)>> {
    if input.username.is_empty() || input.username.len() > 256 || input.password.is_empty()
        || input.password.len() > 72 || input.password.contains('\0')
    {
        return Ok(None);
    }
    let mut db = open_database(path).map_err(internal)?;
    let db = db.transaction().map_err(internal)?;
    let account: Option<(i64, i64, String)> = db.query_row(
        "SELECT id, login_epoch, password FROM users WHERE username = ?1 ORDER BY id LIMIT 1",
        [&input.username], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional().map_err(internal)?;
    let hash = account.as_ref().map(|(_, _, hash)| hash.as_str()).unwrap_or(
        "$2a$10$7EqJtq98hPqEX7fNZaFWoOloIQk3HvmgHc8r.Z6oRjkZMKt4e4PCy",
    );
    if !bcrypt::verify(&input.password, hash).unwrap_or(false) {
        return Ok(None);
    }
    if enabled(&db, "twoFactorEnable").map_err(internal)? {
        let secret = setting(&db, "twoFactorToken").map_err(internal)?.unwrap_or_default();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(internal)?.as_secs();
        if !verify_totp(&secret, &input.two_factor_code, now) {
            return Ok(None);
        }
    }
    Ok(account.map(|(id, epoch, _)| (id, epoch)))
}

fn verify_totp(secret: &str, code: &str, timestamp: u64) -> bool {
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let secret = secret.split_whitespace().collect::<String>().to_ascii_uppercase();
    let Ok(key) = data_encoding::BASE32_NOPAD.decode(secret.trim_end_matches('=').as_bytes()) else {
        return false;
    };
    if key.is_empty() {
        return false;
    }
    let step = timestamp / 30;
    (step.saturating_sub(1)..=step + 1).any(|counter| {
        let mut mac = Hmac::<Sha1>::new_from_slice(&key).expect("HMAC accepts any key length");
        mac.update(&counter.to_be_bytes());
        let hash = mac.finalize().into_bytes();
        let offset = usize::from(hash[19] & 15);
        let value = u32::from_be_bytes([hash[offset], hash[offset+1], hash[offset+2], hash[offset+3]]);
        let expected = format!("{:06}", (value & 0x7fff_ffff) % 1_000_000);
        bool::from(code.as_bytes().ct_eq(expected.as_bytes()))
    })
}

fn random_token() -> HttpResult<String> {
    let mut value = [0; 32];
    getrandom::fill(&mut value).map_err(internal)?;
    let mut token = String::with_capacity(64);
    for byte in value {
        write!(&mut token, "{byte:02x}").map_err(internal)?;
    }
    Ok(token)
}

fn cookie(headers: &HeaderMap) -> Option<&str> {
    let parts = headers.get(header::COOKIE)?.to_str().ok()?.split(';');
    for part in parts {
        if let Some((name, value)) = part.trim().split_once('=') {
            if name == COOKIE {
                return Some(value);
            }
        }
    }
    None
}

fn session_or_new(state: &Preview, headers: &HeaderMap) -> HttpResult<(String, String, bool)> {
    let mut sessions = state.sessions.lock().map_err(internal)?;
    sessions.retain(|_, entry| entry.expires > Instant::now());
    if let Some(id) = cookie(headers) {
        if let Some(session) = sessions.get(id) {
            return Ok((id.into(), session.csrf.clone(), false));
        }
    }
    if sessions.len() >= MAX_SESSIONS {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    let id = random_token()?;
    let csrf = random_token()?;
    sessions.insert(id.clone(), Session { csrf: csrf.clone(), owner: None, expires: Instant::now() + SESSION_TTL });
    Ok((id, csrf, true))
}

fn check_csrf(state: &Preview, headers: &HeaderMap) -> HttpResult<String> {
    let id = cookie(headers).ok_or(StatusCode::FORBIDDEN)?;
    let supplied = headers.get("x-csrf-token").ok_or(StatusCode::FORBIDDEN)?;
    let sessions = state.sessions.lock().map_err(internal)?;
    let session = sessions.get(id).filter(|s| s.expires > Instant::now()).ok_or(StatusCode::FORBIDDEN)?;
    if !bool::from(session.csrf.as_bytes().ct_eq(supplied.as_bytes())) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(id.into())
}

async fn logged_in(state: &Preview, headers: &HeaderMap) -> HttpResult<bool> {
    let owner = {
        let sessions = state.sessions.lock().map_err(internal)?;
        cookie(headers).and_then(|id| sessions.get(id))
            .filter(|s| s.expires > Instant::now()).and_then(|s| s.owner)
    };
    let Some((id, epoch)) = owner else {
        return Ok(false);
    };
    let path = state.database.clone();
    tokio::task::spawn_blocking(move || {
        open_database(&path).map_err(internal)?.query_row(
            "SELECT EXISTS(SELECT 1 FROM users WHERE id = ?1 AND login_epoch = ?2)",
            (id, epoch), |row| row.get::<_, bool>(0),
        ).map_err(internal)
    }).await.map_err(internal)?
}

fn success(value: impl serde::Serialize) -> Value {
    json!({"success": true, "msg": "", "obj": value})
}

fn response(state: &Preview, body: impl IntoResponse, cookie: Option<&str>) -> HttpResult<Response> {
    let mut response = body.into_response();
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(token) = cookie {
        response.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&format!(
            "{COOKIE}={token}; Path={}; HttpOnly; SameSite=Strict", state.base,
        )).map_err(internal)?);
    }
    Ok(response)
}

fn internal(_: impl std::fmt::Display) -> StatusCode {
    StatusCode::INTERNAL_SERVER_ERROR
}

#[cfg(test)]
mod tests {
    use axum::{body::{to_bytes, Body}, http::Request};
    use tower::ServiceExt;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn rejected_xray_change_rolls_back_both_settings() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("xray-check");
        std::fs::write(&binary, r#"#!/bin/sh
test "$1" = run && test "$2" = -test && test "$3" = -c || exit 1
if grep -q rejected "$4"; then exit 13; fi
"#).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE settings (id INTEGER PRIMARY KEY, key TEXT, value TEXT);
             CREATE TABLE inbounds (id INTEGER, listen TEXT, port INTEGER, protocol TEXT, tag TEXT,
                 settings TEXT, stream_settings TEXT, sniffing TEXT, disable_flow INTEGER,
                 enable INTEGER, node_id INTEGER);
             CREATE TABLE outbound_subscriptions (enabled INTEGER);
             CREATE TABLE delegated_clients (client_id INTEGER);
             CREATE TABLE inbound_fallbacks (id INTEGER);
             CREATE TABLE nodes (id INTEGER);"
        ).unwrap();
        let good = XraySettingsForm {
            xray_setting: json!({"outbounds":[{"tag":"kept","protocol":"freedom"}]}).to_string(),
            outbound_test_url: "https://example.test/first".into(),
        };
        save_xray_settings(&mut db, &binary, good).unwrap();
        let original = setting(&db, "xrayTemplateConfig").unwrap();
        let bad = XraySettingsForm {
            xray_setting: json!({"outbounds":[{"tag":"rejected","protocol":"freedom"}]}).to_string(),
            outbound_test_url: "https://example.test/second".into(),
        };
        assert_eq!(save_xray_settings(&mut db, &binary, bad), Err(StatusCode::UNPROCESSABLE_ENTITY));
        assert_eq!(setting(&db, "xrayTemplateConfig").unwrap(), original);
        assert_eq!(setting(&db, "xrayOutboundTestUrl").unwrap().as_deref(), Some("https://example.test/first"));
    }

    #[test]
    fn totp_uses_existing_base32_normalization_and_clock_skew() {
        let key = "gezd gnbv gy3t qojq gezd gnbv gy3t qojq";
        assert!(verify_totp(key, "287082", 59));
        assert!(verify_totp(key, "287082", 89));
        assert!(!verify_totp(key, "287082", 119));
        assert!(!verify_totp("invalid!", "287082", 59));
    }

    #[tokio::test]
    async fn preview_loads_existing_base_path_and_login_epoch() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("x-ui.db");
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE settings (id INTEGER, key TEXT, value TEXT);
             CREATE TABLE users (id INTEGER, username TEXT, login_epoch INTEGER, password TEXT);
             INSERT INTO settings VALUES (1, 'webBasePath', '/saved/base/');",
        ).unwrap();
        db.execute("INSERT INTO users VALUES (1, 'owner', 4, ?1)",
            [bcrypt::hash("original password", 4).unwrap()]).unwrap();
        for page in ["index.html", "login.html"] {
            std::fs::write(temp.path().join(page),
                format!("<html><head><script src=\"/assets/main.js\"></script></head><body>{page}</body></html>")).unwrap();
        }
        let app = router(&db_path, temp.path()).unwrap();

        let page = app.clone().oneshot(Request::builder().uri("/saved/base/").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(page.status(), 200);
        let initial_cookie = page.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned();
        let page = to_bytes(page.into_body(), 4096).await.unwrap();
        let page = std::str::from_utf8(&page).unwrap();
        assert!(page.contains("/saved/base/assets/main.js"));
        let token = page.split("name=\"csrf-token\" content=\"").nth(1).unwrap().split('"').next().unwrap();
        let credentials = json!({"username": "owner", "password": "original password"});
        let submit = |csrf: Option<&str>| {
            let mut request = Request::builder().method("POST").uri("/saved/base/login")
                .header(header::COOKIE, &initial_cookie).header(header::CONTENT_TYPE, "application/json");
            if let Some(csrf) = csrf { request = request.header("x-csrf-token", csrf); }
            request.body(Body::from(credentials.to_string())).unwrap()
        };
        assert_eq!(app.clone().oneshot(submit(None)).await.unwrap().status(), 403);
        let logged_in = app.clone().oneshot(submit(Some(token))).await.unwrap();
        assert_eq!(logged_in.status(), 200);
        let owner_cookie = logged_in.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned();
        assert_ne!(initial_cookie, owner_cookie);
        let denied = app.clone().oneshot(Request::builder()
            .uri("/saved/base/panel/api/clients/list")
            .header(header::COOKIE, &initial_cookie).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        let request = |path| Request::builder().uri(path).header(header::COOKIE, &owner_cookie).body(Body::empty()).unwrap();
        assert_eq!(app.clone().oneshot(request("/saved/base/panel/")).await.unwrap().status(), 200);
        assert_eq!(app.clone().oneshot(request("/saved/base/panel/api/server/status")).await.unwrap().status(), 501);
        db.execute("UPDATE users SET login_epoch = login_epoch + 1", []).unwrap();
        assert_eq!(app.oneshot(request("/saved/base/panel/api/server/status")).await.unwrap().status(), 401);
    }

    #[tokio::test]
    async fn staged_panel_configures_restricted_owner_and_preserves_source_data() {
        let temp = tempfile::tempdir().unwrap();
        let source_path = temp.path().join("original.db");
        let db = Connection::open(&source_path).unwrap();
        db.execute_batch(
            "CREATE TABLE settings (id INTEGER, key TEXT, value TEXT);
             CREATE TABLE users (id INTEGER, username TEXT, login_epoch INTEGER, password TEXT);
             CREATE TABLE clients (id INTEGER, sub_id TEXT, total_gb INTEGER);
             INSERT INTO clients VALUES (4, 'existing-subscription', 200);
             INSERT INTO settings VALUES (1, 'webBasePath', '/saved/');"
        ).unwrap();
        db.execute("INSERT INTO users VALUES (1, 'owner', 4, ?1)",
            [bcrypt::hash("original password", 4).unwrap()]).unwrap();
        for page in ["index.html", "login.html"] {
            std::fs::write(temp.path().join(page), "<html><head></head><body></body></html>").unwrap();
        }
        db.execute_batch(
            "CREATE TABLE inbounds (id INTEGER, tag TEXT, protocol TEXT, settings TEXT);
             CREATE TABLE outbound_traffics (id INTEGER, tag TEXT, up INTEGER, down INTEGER, total INTEGER);
             INSERT INTO outbound_traffics VALUES (3, 'saved', 9007199254740993, 60, 75);"
        ).unwrap();
        db.execute(
            "INSERT INTO inbounds VALUES (9, 'local-vless', 'vless', ?1)",
            [r#"{"clients":[{"reverse":{"tag":" client-reverse "}}]}"#],
        ).unwrap();
        let original_config = json!({
            "outbounds": [{"protocol":"aether","tag":"saved","settings":{"extension":{"values":[1,2,3]}}}],
            "routing": {"rules":[{"outboundTag":"saved"},{"outboundTag":"direct"}]},
            "customExtension": {"preserved": true}
        });
        let wrapped = json!({"xraySetting": json!({"xraySetting": original_config.to_string()})});
        db.execute(
            "INSERT INTO settings VALUES (2, 'xrayTemplateConfig', ?1)",
            [wrapped.to_string()],
        ).unwrap();
        let staging = MigrationPreview::from_database(&source_path, temp.path()).unwrap();
        let app = &staging.app;
        let csrf = app.clone().oneshot(Request::builder().uri("/saved/csrf-token")
            .body(Body::empty()).unwrap()).await.unwrap();
        let guest = session_cookie(csrf.headers());
        let token = response_json(csrf).await["obj"].as_str().unwrap().to_owned();

        let login = app.clone().oneshot(json_request("POST", "/saved/login", &guest, &token, json!({
            "username":"owner", "password":"original password"
        }))).await.unwrap();
        let owner = session_cookie(login.headers());
        let csrf = app.clone().oneshot(Request::builder().uri("/saved/csrf-token")
            .header(header::COOKIE, &owner).body(Body::empty()).unwrap()).await.unwrap();
        let token = response_json(csrf).await["obj"].as_str().unwrap().to_owned();

        let read_saved = app.clone().oneshot(json_request(
            "POST", "/saved/panel/api/xray/", &owner, &token, Value::Null,
        )).await.unwrap();
        assert_eq!(read_saved.status(), StatusCode::OK);
        let wire = response_json(read_saved).await;
        let settings: Value = serde_json::from_str(wire["obj"].as_str().unwrap()).unwrap();
        assert_eq!(settings["xraySetting"], original_config);
        assert_eq!(settings["inboundTags"], json!(["local-vless"]));
        assert_eq!(settings["clientReverseTags"], json!(["client-reverse"]));
        let bad_csrf = app.clone().oneshot(json_request(
            "POST", "/saved/panel/api/xray/", &owner, "invalid", Value::Null,
        )).await.unwrap();
        assert_eq!(bad_csrf.status(), StatusCode::FORBIDDEN);
        let defaults = app.clone().oneshot(json_request(
            "GET", "/saved/panel/api/xray/getDefaultJsonConfig", &owner, &token, Value::Null,
        )).await.unwrap();
        assert!(response_json(defaults).await["obj"]["outbounds"].is_array());
        let traffic_path = "/saved/panel/api/xray/getOutboundsTraffic";
        let denied = app.clone().oneshot(json_request("GET", traffic_path, &guest, "", Value::Null)).await.unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        let traffic = app.clone().oneshot(json_request("GET", traffic_path, &owner, "", Value::Null)).await.unwrap();
        assert_eq!(response_json(traffic).await["obj"], json!([
            {"id": 3, "tag": "saved", "up": 9007199254740993_i64, "down": 60, "total": 75}
        ]));

        let added = app.clone().oneshot(json_request("POST", "/saved/panel/api/restricted-owners", &owner, &token, json!({
            "username":"limited", "loginSlug":"limited-login", "password":"limited account password"
        }))).await.unwrap();
        assert_eq!(added.status(), StatusCode::CREATED);
        let id = response_json(added).await["obj"]["id"].as_i64().unwrap();
        let delegated = app.clone().oneshot(json_request("POST", "/saved/restricted/api/login/limited-login", "", "", json!({
            "username":"limited", "password":"limited account password"
        }))).await.unwrap();
        assert_eq!(delegated.status(), StatusCode::OK);
        let bearer = response_json(delegated).await["token"].as_str().unwrap().to_owned();
        for (path, expected) in [
            ("/saved/restricted/api/inbounds/add", StatusCode::FORBIDDEN),
            ("/saved/panel/api/restricted-owners", StatusCode::UNAUTHORIZED),
        ] {
            let attempt = app.clone().oneshot(Request::builder().method("POST").uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"username":"bad","loginSlug":"bad"}"#)).unwrap()).await.unwrap();
            assert_eq!(attempt.status(), expected);
        }
        let deleted = app.clone().oneshot(json_request("DELETE", &format!("/saved/panel/api/restricted-owners/{id}"),
            &owner, &token, Value::Null)).await.unwrap();
        assert_eq!(deleted.status(), StatusCode::OK);
        assert!(crate::preflight::compare_sqlite(&source_path, &staging.snapshot_path()).unwrap().is_empty());
        let source_tables: i64 = db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'rust_restricted%'", [], |row| row.get(0)
        ).unwrap();
        assert_eq!(source_tables, 0);
    }

    fn session_cookie(headers: &HeaderMap) -> String {
        headers[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned()
    }

    async fn response_json(response: Response) -> Value {
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap()
    }

    fn json_request(method: &str, path: &str, cookie: &str, csrf: &str, value: Value) -> Request<Body> {
        Request::builder().method(method).uri(path)
            .header(header::COOKIE, cookie).header("x-csrf-token", csrf)
            .header(header::CONTENT_TYPE, "application/json").body(Body::from(value.to_string())).unwrap()
    }
}
