use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{DefaultBodyLimit, Path as RoutePath, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::{
    permissions::{Operation, Role},
    restricted_owner,
};

#[derive(Clone)]
struct ApiState {
    database: PathBuf,
    login_slots: Arc<Semaphore>,
}

type ApiResult<T> = Result<T, StatusCode>;

/// Mount under the restricted-owner prefix of the panel's HTTP server.
pub fn router(database: impl Into<PathBuf>) -> Router {
    Router::new()
        .route("/login/{slug}", post(login))
        .route("/logout", post(logout))
        .route("/admins", get(admins))
        .route("/client-inbound-choices", get(client_inbound_choices))
        .fallback(denied)
        .layer(DefaultBodyLimit::max(4096))
        .with_state(ApiState {
            database: database.into(),
            login_slots: Arc::new(Semaphore::new(1)),
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    username: String,
    password: String,
}

#[derive(Serialize)]
struct LoginResponse {
    token: String,
}

async fn login(
    State(state): State<ApiState>,
    RoutePath(slug): RoutePath<String>,
    Json(credentials): Json<Login>,
) -> ApiResult<Response> {
    let slot = state
        .login_slots
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let token = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let mut db = open_db(&state.database, false)?;
        restricted_owner::login(&mut db, &slug, &credentials.username, &credentials.password, now()?)
            .map_err(internal_error)?
            .ok_or(StatusCode::UNAUTHORIZED)
    })
    .await
    .map_err(internal_error)??;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(LoginResponse { token })).into_response())
}

async fn logout(State(state): State<ApiState>, headers: HeaderMap) -> ApiResult<StatusCode> {
    let token = bearer_token(&headers)?.to_owned();
    tokio::task::spawn_blocking(move || {
        let db = open_db(&state.database, false)?;
        restricted_owner::logout(&db, &token).map_err(internal_error)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(internal_error)?
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Admin {
    id: i64,
    username: String,
    group_id: i64,
    enabled: bool,
    quota_bytes: i64,
    used_bytes: i64,
}

async fn admins(State(state): State<ApiState>, headers: HeaderMap) -> ApiResult<Json<Vec<Admin>>> {
    authorized_read(state, headers, Operation::ReadDelegatedAdmins, |db| {
        let mut query = db.prepare(
            "SELECT id, username, group_id, enabled, quota_bytes, used_bytes
             FROM delegated_admins ORDER BY id",
        )?;
        let rows = query.query_map([], |row| {
            Ok(Admin {
                id: row.get(0)?,
                username: row.get(1)?,
                group_id: row.get(2)?,
                enabled: row.get(3)?,
                quota_bytes: row.get(4)?,
                used_bytes: row.get(5)?,
            })
        })?;
        rows.collect()
    })
    .await
    .map(Json)
}

#[derive(Serialize)]
struct InboundChoice {
    id: i64,
    remark: String,
    protocol: String,
}

async fn client_inbound_choices(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<InboundChoice>>> {
    authorized_read(state, headers, Operation::ListClientInboundChoices, |db| {
        let mut query = db.prepare(
            "SELECT id, COALESCE(remark, ''), protocol FROM inbounds
             WHERE enable = 1 AND node_id IS NULL
               AND protocol IN ('vless', 'vmess', 'trojan', 'shadowsocks', 'hysteria')
             ORDER BY id",
        )?;
        let rows = query.query_map([], |row| {
            Ok(InboundChoice {
                id: row.get(0)?,
                remark: row.get(1)?,
                protocol: row.get(2)?,
            })
        })?;
        rows.collect()
    })
    .await
    .map(Json)
}

async fn denied(State(state): State<ApiState>, headers: HeaderMap) -> ApiResult<StatusCode> {
    authorized_read(state, headers, Operation::ListInbounds, |_| Ok(StatusCode::FORBIDDEN)).await
}

async fn authorized_read<T: Send + 'static>(
    state: ApiState,
    headers: HeaderMap,
    operation: Operation,
    read: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
) -> ApiResult<T> {
    let token = bearer_token(&headers)?.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut db = open_db(&state.database, true)?;
        let snapshot = db.transaction().map_err(internal_error)?;
        if restricted_owner::session_account(&snapshot, &token, now()?)
            .map_err(internal_error)?
            .is_none()
        {
            return Err(StatusCode::UNAUTHORIZED);
        }
        Role::RestrictedOwner.authorize(operation).map_err(|_| StatusCode::FORBIDDEN)?;
        read(&snapshot).map_err(internal_error)
    })
    .await
    .map_err(internal_error)?
}

fn bearer_token(headers: &HeaderMap) -> ApiResult<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, token)| {
            scheme.eq_ignore_ascii_case("bearer")
                && token.len() == 64
                && token.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .map(|(_, token)| token)
        .ok_or(StatusCode::UNAUTHORIZED)
}

fn open_db(path: &Path, read_only: bool) -> ApiResult<Connection> {
    let flags = if read_only {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let db = Connection::open_with_flags(path, flags).map_err(internal_error)?;
    db.busy_timeout(Duration::from_secs(2)).map_err(internal_error)?;
    Ok(db)
}

fn now() -> ApiResult<i64> {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).map_err(internal_error)?;
    i64::try_from(elapsed.as_secs()).map_err(internal_error)
}

fn internal_error(_: impl std::fmt::Display) -> StatusCode {
    StatusCode::INTERNAL_SERVER_ERROR
}

#[cfg(test)]
mod tests {
    use axum::{body::{to_bytes, Body}, http::{Method, Request}};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::*;
    use crate::restricted_owner::AccountChange;

    #[tokio::test]
    async fn restricted_owner_can_read_only_the_allowed_views() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("x-ui.db");
        let mut db = Connection::open(&path).unwrap();
        restricted_owner::migrate(&mut db).unwrap();
        restricted_owner::save(&mut db, Role::Owner, None, AccountChange {
            login_slug: "operator",
            username: "assigned-operator",
            password: Some("example test password"),
        }).unwrap();
        db.execute_batch(
            "CREATE TABLE delegated_admins (id INTEGER, username TEXT, group_id INTEGER,
                 enabled BOOLEAN, quota_bytes INTEGER, used_bytes INTEGER, password_hash TEXT);
             INSERT INTO delegated_admins VALUES (9, 'admin', 2, 1, 200, 15, 'private');
             CREATE TABLE inbounds (id INTEGER, remark TEXT, protocol TEXT, enable BOOLEAN,
                 node_id INTEGER, settings TEXT);
             INSERT INTO inbounds VALUES
                 (1, 'eligible', 'vless', 1, NULL, 'private'),
                 (2, 'disabled', 'vless', 0, NULL, 'private'),
                 (3, 'remote', 'vless', 1, 2, 'private');",
        ).unwrap();
        let api = router(path);
        assert_eq!(request(&api, Method::GET, "/admins", None, None).await.status(), 401);
        let response = request(&api, Method::POST, "/login/operator", None, Some(json!({
            "username": "assigned-operator",
            "password": "example test password",
        }))).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let login = json_body(response).await;
        let token = login["token"].as_str().unwrap();

        let response = request(&api, Method::GET, "/admins", Some(token), None).await;
        assert_eq!(json_body(response).await, json!([{
            "id": 9, "username": "admin", "groupId": 2, "enabled": true,
            "quotaBytes": 200, "usedBytes": 15,
        }]));
        let response = request(&api, Method::GET, "/client-inbound-choices", Some(token), None).await;
        assert_eq!(json_body(response).await, json!([{
            "id": 1, "remark": "eligible", "protocol": "vless",
        }]));

        for (method, path) in [
            (Method::GET, "/inbounds"),
            (Method::POST, "/inbounds/add"),
            (Method::POST, "/inbounds/update/1"),
            (Method::DELETE, "/inbounds/1"),
            (Method::GET, "/outbounds"),
            (Method::POST, "/routing"),
            (Method::POST, "/restricted-owners"),
        ] {
            assert_eq!(request(&api, method, path, Some(token), None).await.status(), 403, "{path}");
        }
        assert_eq!(request(&api, Method::POST, "/logout", Some(token), None).await.status(), 204);
        assert_eq!(request(&api, Method::GET, "/admins", Some(token), None).await.status(), 401);
    }

    async fn request(
        api: &Router, method: Method, path: &str, token: Option<&str>, body: Option<Value>,
    ) -> Response {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = if let Some(body) = body {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        } else {
            Body::empty()
        };
        api.clone().oneshot(request.body(body).unwrap()).await.unwrap()
    }

    async fn json_body(response: Response) -> Value {
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap()
    }
}
