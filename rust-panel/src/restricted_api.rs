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
use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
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
        .route("/admins", get(admins).post(create_admin))
        .route("/admins/{id}", axum::routing::patch(update_admin).delete(delete_admin))
        .route("/admins/{id}/quota", post(set_admin_quota))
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

const MAX_QUOTA_BYTES: i64 = 1_000_000 * (1 << 30);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AdminInput {
    username: String,
    password: String,
    group_id: i64,
    enabled: bool,
    quota_bytes: i64,
}

fn admin_username(value: &str) -> Option<String> {
    let name = value.trim().to_lowercase();
    (!name.is_empty() && name.len() <= 64 && !name.chars().any(char::is_control))
        .then_some(name)
}

fn valid_admin_password(password: &str) -> bool {
    (8..=72).contains(&password.len()) && !password.contains('\0')
}

async fn create_admin(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(input): Json<AdminInput>,
) -> ApiResult<impl IntoResponse> {
    let username = admin_username(&input.username).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    if !valid_admin_password(&input.password)
        || input.group_id <= 0
        || !valid_quota(input.quota_bytes)
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }

    let token = bearer_token(&headers)?.to_owned();
    let slot = state.login_slots.clone().try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let id = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        // Check before doing expensive hashing, then again inside the write transaction.
        let db = open_db(&state.database, true)?;
        authorize(&db, &token, Operation::CreateDelegatedAdmin)?;
        drop(db);
        let hash = bcrypt::hash(&input.password, 10).map_err(internal_error)?;
        write_authorized(&state, &token, Operation::CreateDelegatedAdmin, |db| {
            let group_exists = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM delegated_groups WHERE id = ?1)",
                [input.group_id],
                |row| row.get::<_, bool>(0),
            ).map_err(internal_error)?;
            if !group_exists {
                return Err(StatusCode::UNPROCESSABLE_ENTITY);
            }
            let count = db.execute(
                "INSERT INTO delegated_admins
                    (username, password_hash, group_id, enabled, quota_bytes, used_bytes, session_epoch)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, 0)
                 ON CONFLICT(username) DO NOTHING",
                params![username, hash, input.group_id, input.enabled, input.quota_bytes],
            ).map_err(internal_error)?;
            if count == 0 {
                return Err(StatusCode::CONFLICT);
            }
            Ok(db.last_insert_rowid())
        })
    }).await.map_err(internal_error)??;
    Ok((StatusCode::CREATED, Json(serde_json::json!({ "id": id }))))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AdminUpdate {
    username: Option<String>,
    password: Option<String>,
    enabled: Option<bool>,
}

async fn update_admin(
    State(state): State<ApiState>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
    Json(input): Json<AdminUpdate>,
) -> ApiResult<StatusCode> {
    let username = input.username.as_deref().map(|name| {
        admin_username(name).ok_or(StatusCode::UNPROCESSABLE_ENTITY)
    }).transpose()?;
    if input.password.as_deref().is_some_and(|password| !valid_admin_password(password))
        || (username.is_none() && input.password.is_none() && input.enabled.is_none())
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let token = bearer_token(&headers)?.to_owned();
    let slot = if input.password.is_some() {
        Some(state.login_slots.clone().try_acquire_owned().map_err(|_| StatusCode::TOO_MANY_REQUESTS)?)
    } else {
        None
    };
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let hash = if let Some(password) = input.password {
            let db = open_db(&state.database, true)?;
            authorize(&db, &token, Operation::UpdateDelegatedAdmin)?;
            Some(bcrypt::hash(password, 10).map_err(internal_error)?)
        } else {
            None
        };
        write_authorized(&state, &token, Operation::UpdateDelegatedAdmin, |db| {
            if let Some(name) = &username {
                let taken = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM delegated_admins WHERE username = ?1 AND id <> ?2)",
                    params![name, id],
                    |row| row.get::<_, bool>(0),
                ).map_err(internal_error)?;
                if taken {
                    return Err(StatusCode::CONFLICT);
                }
            }
            let count = db.execute(
                "UPDATE delegated_admins SET
                    username = COALESCE(?1, username),
                    password_hash = COALESCE(?2, password_hash),
                    enabled = COALESCE(?3, enabled),
                    session_epoch = session_epoch + CASE
                        WHEN COALESCE(?1, username) <> username OR ?2 IS NOT NULL
                             OR COALESCE(?3, enabled) <> enabled THEN 1 ELSE 0 END
                 WHERE id = ?4",
                params![username, hash, input.enabled, id],
            ).map_err(internal_error)?;
            admin_write_result(count)
        })
    }).await.map_err(internal_error)?
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct QuotaInput {
    quota_bytes: i64,
}

async fn set_admin_quota(
    State(state): State<ApiState>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
    Json(input): Json<QuotaInput>,
) -> ApiResult<StatusCode> {
    if !valid_quota(input.quota_bytes) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let token = bearer_token(&headers)?.to_owned();
    tokio::task::spawn_blocking(move || {
        write_authorized(&state, &token, Operation::AdjustDelegatedAdminQuota, |db| {
            let count = db.execute(
                "UPDATE delegated_admins SET quota_bytes = ?1 WHERE id = ?2",
                params![input.quota_bytes, id],
            ).map_err(internal_error)?;
            admin_write_result(count)
        })
    }).await.map_err(internal_error)?
}

async fn delete_admin(
    State(state): State<ApiState>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    let token = bearer_token(&headers)?.to_owned();
    tokio::task::spawn_blocking(move || {
        write_authorized(&state, &token, Operation::DeleteDelegatedAdmin, |db| {
            // Removing a ledger owner would bypass the account's client restrictions.
            let referenced = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM delegated_clients WHERE admin_id = ?1)
                     OR EXISTS(SELECT 1 FROM delegated_sales_orders WHERE admin_id = ?1)",
                [id],
                |row| row.get::<_, bool>(0),
            ).map_err(internal_error)?;
            if referenced {
                return Err(StatusCode::CONFLICT);
            }
            let count = db.execute("DELETE FROM delegated_admins WHERE id = ?1", [id])
                .map_err(internal_error)?;
            admin_write_result(count)
        })
    }).await.map_err(internal_error)?
}

fn valid_quota(quota: i64) -> bool {
    (1..=MAX_QUOTA_BYTES).contains(&quota)
}

fn admin_write_result(count: usize) -> ApiResult<StatusCode> {
    if count == 0 {
        Err(StatusCode::NOT_FOUND)
    } else {
        Ok(StatusCode::NO_CONTENT)
    }
}

fn write_authorized<T>(
    state: &ApiState,
    token: &str,
    operation: Operation,
    write: impl FnOnce(&Connection) -> ApiResult<T>,
) -> ApiResult<T> {
    let mut db = open_db(&state.database, false)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(internal_error)?;
    authorize(&tx, token, operation)?;
    let result = write(&tx)?;
    tx.commit().map_err(internal_error)?;
    Ok(result)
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
        authorize(&snapshot, &token, operation)?;
        read(&snapshot).map_err(internal_error)
    })
    .await
    .map_err(internal_error)?
}

fn authorize(db: &Connection, token: &str, operation: Operation) -> ApiResult<()> {
    if restricted_owner::session_account(db, token, now()?)
        .map_err(internal_error)?
        .is_none()
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Role::RestrictedOwner.authorize(operation).map_err(|_| StatusCode::FORBIDDEN)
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
    async fn restricted_owner_can_manage_admins_without_access_to_network_settings() {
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
            "CREATE TABLE delegated_admins (id INTEGER PRIMARY KEY, username TEXT UNIQUE, group_id INTEGER,
                 enabled BOOLEAN, quota_bytes INTEGER, used_bytes INTEGER, password_hash TEXT, session_epoch INTEGER);
             CREATE TABLE delegated_groups (id INTEGER PRIMARY KEY);
             CREATE TABLE delegated_clients (id INTEGER PRIMARY KEY, admin_id INTEGER);
             CREATE TABLE delegated_sales_orders (reference TEXT PRIMARY KEY, admin_id INTEGER);
             INSERT INTO delegated_groups VALUES (2);
             INSERT INTO delegated_admins VALUES (9, 'admin', 2, 1, 200, 15, 'private', 0);
             INSERT INTO delegated_clients VALUES (1, 9);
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

        let new_admin = json!({
            "username": " New-Admin ", "groupId": 2, "enabled": true,
            "password": "delegated test password", "quotaBytes": 500,
        });
        assert_eq!(request(&api, Method::POST, "/admins", None, Some(new_admin.clone())).await.status(), 401);
        let response = request(&api, Method::POST, "/admins", Some(token), Some(new_admin.clone())).await;
        assert_eq!(response.status(), 201);
        let id = json_body(response).await["id"].as_i64().unwrap();
        let (username, hash): (String, String) = db.query_row(
            "SELECT username, password_hash FROM delegated_admins WHERE id = ?1",
            [id], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(username, "new-admin");
        assert!(bcrypt::verify("delegated test password", &hash).unwrap());
        assert_eq!(request(&api, Method::POST, "/admins", Some(token), Some(new_admin)).await.status(), 409);

        assert_eq!(request(&api, Method::POST, "/admins/9/quota", Some(token),
            Some(json!({"quotaBytes": 0}))).await.status(), 422);
        assert_eq!(request(&api, Method::POST, "/admins/9/quota", Some(token),
            Some(json!({"quotaBytes": 190}))).await.status(), 204);
        let (quota, used): (i64, i64) = db.query_row(
            "SELECT quota_bytes, used_bytes FROM delegated_admins WHERE id = 9",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!((quota, used), (190, 15));
        assert_eq!(request(&api, Method::DELETE, "/admins/9", Some(token), None).await.status(), 409);
        let added_path = format!("/admins/{id}");
        assert_eq!(request(&api, Method::PATCH, &added_path, Some(token),
            Some(json!({"username": "Changed", "enabled": false}))).await.status(), 204);
        assert_eq!(request(&api, Method::PATCH, &added_path, Some(token),
            Some(json!({"username": "Changed", "enabled": false}))).await.status(), 204);
        let updated: (String, bool, i64) = db.query_row(
            "SELECT username, enabled, session_epoch FROM delegated_admins WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(updated, ("changed".into(), false, 1));
        assert_eq!(request(&api, Method::PATCH, &added_path, None,
            Some(json!({"enabled": true}))).await.status(), 401);
        assert_eq!(request(&api, Method::PATCH, &added_path, Some(token),
            Some(json!({"groupId": 2}))).await.status(), 422);
        assert_eq!(request(&api, Method::DELETE, &added_path, Some(token), None).await.status(), 204);
        assert_eq!(request(&api, Method::DELETE, &added_path, Some(token), None).await.status(), 404);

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
        assert_eq!(request(&api, Method::POST, "/admins/9/quota", Some(token),
            Some(json!({"quotaBytes": 400}))).await.status(), 401);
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
