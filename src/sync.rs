use crate::auth::AuthenticatedUser;
use crate::proxy::prewarm;
use crate::state::AppState;
use axum::{
    Extension, Json,
    extract::{Query, State},
    http::StatusCode,
    response::{
        IntoResponse,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures_util::stream::Stream;
use serde::{Deserialize, Serialize};
use std::{
    convert::Infallible,
    hash::{DefaultHasher, Hash, Hasher},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio_stream::{StreamExt, wrappers::BroadcastStream};

const MAX_ACTIVITY_EVENTS: usize = 50;
const DISCONNECT_GRACE: Duration = Duration::from_secs(3);
static CONNECTION_SEQUENCE: AtomicU64 = AtomicU64::new(1);
static ACTIVITY_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SyncState {
    pub active_channel_url: Option<String>,
    pub active_channel_name: Option<String>,
    pub is_playing: bool,
    pub updated_at: u64,
    pub updated_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Viewer {
    pub viewer_id: String,
    pub account_name: String,
    pub device_label: String,
}

#[derive(Debug, Clone)]
pub struct PresenceEntry {
    pub viewer: Viewer,
    pub principal: String,
    pub connection_token: u64,
    pub last_sequence: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum ActivityAction {
    Started,
    Switched,
    Paused,
    Resumed,
    Stopped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityEvent {
    pub id: String,
    pub timestamp: u64,
    pub account_name: String,
    pub device_label: String,
    pub action: ActivityAction,
    pub from_channel: Option<String>,
    pub to_channel: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncSnapshot {
    pub revision: u64,
    #[serde(flatten)]
    pub playback: SyncState,
    pub viewers: Vec<Viewer>,
    pub activity: Vec<ActivityEvent>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncQuery {
    pub client_id: Option<String>,
    pub device_label: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncUpdateRequest {
    pub active_channel_url: Option<String>,
    pub active_channel_name: Option<String>,
    pub is_playing: Option<bool>,
    pub client_id: String,
    pub sequence: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncDeleteQuery {
    pub client_id: Option<String>,
    pub sequence: Option<u64>,
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn bounded(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn viewer_id(client_id: &str) -> String {
    let mut hasher = DefaultHasher::new();
    client_id.hash(&mut hasher);
    format!("{:x}", hasher.finish())
}

async fn snapshot(state: &AppState) -> SyncSnapshot {
    let playback = state.sync_state.read().await.clone();
    let mut viewers = state
        .viewers
        .read()
        .await
        .values()
        .map(|entry| entry.viewer.clone())
        .collect::<Vec<_>>();
    viewers.sort_by(|a, b| {
        a.account_name
            .cmp(&b.account_name)
            .then(a.device_label.cmp(&b.device_label))
            .then(a.viewer_id.cmp(&b.viewer_id))
    });
    let activity = state.activity.read().await.iter().cloned().collect();

    SyncSnapshot {
        revision: 0,
        playback,
        viewers,
        activity,
    }
}

async fn broadcast_snapshot(state: &AppState) -> SyncSnapshot {
    let _publish_guard = state.sync_publish_lock.lock().await;
    let mut current = snapshot(state).await;
    current.revision = state.sync_revision.fetch_add(1, Ordering::Relaxed) + 1;
    if let Err(error) = state.sync_tx.send(current.clone()) {
        tracing::debug!("sync broadcast skipped (no receivers): {}", error);
    }
    current
}

struct ConnectionGuard {
    state: AppState,
    client_id: String,
    connection_token: u64,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let state = self.state.clone();
        let client_id = self.client_id.clone();
        let connection_token = self.connection_token;

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };

        handle.spawn(async move {
            tokio::time::sleep(DISCONNECT_GRACE).await;

            let removed = {
                let mut viewers = state.viewers.write().await;
                let still_same_connection = viewers
                    .get(&client_id)
                    .is_some_and(|entry| entry.connection_token == connection_token);
                if still_same_connection {
                    viewers.remove(&client_id);
                    true
                } else {
                    false
                }
            };

            if !removed {
                return;
            }

            tracing::info!(client_id = %client_id, "SSE client disconnected");
            if state.viewers.read().await.is_empty() {
                state.activity.write().await.clear();
            }
            broadcast_snapshot(&state).await;
        });
    }
}

pub async fn is_channel_change(state: &AppState, channel_url: &str) -> bool {
    let current = state.sync_state.read().await;
    current.active_channel_url.as_deref() != Some(channel_url)
}

fn activity_action(previous: &SyncState, next: &SyncState) -> Option<ActivityAction> {
    match (
        previous.active_channel_url.as_deref(),
        next.active_channel_url.as_deref(),
    ) {
        (None, Some(_)) => Some(ActivityAction::Started),
        (Some(_), None) => Some(ActivityAction::Stopped),
        (Some(previous_url), Some(next_url)) if previous_url != next_url => {
            Some(ActivityAction::Switched)
        }
        (Some(_), Some(_)) if previous.is_playing && !next.is_playing => {
            Some(ActivityAction::Paused)
        }
        (Some(_), Some(_)) if !previous.is_playing && next.is_playing => {
            Some(ActivityAction::Resumed)
        }
        _ => None,
    }
}

async fn authorize_mutation(
    state: &AppState,
    client_id: &str,
    principal: &str,
    sequence: u64,
) -> Result<Viewer, StatusCode> {
    let mut viewers = state.viewers.write().await;
    let entry = viewers.get_mut(client_id).ok_or(StatusCode::UNAUTHORIZED)?;
    if entry.principal != principal {
        return Err(StatusCode::FORBIDDEN);
    }
    if sequence <= entry.last_sequence {
        return Err(StatusCode::CONFLICT);
    }

    entry.last_sequence = sequence;
    Ok(entry.viewer.clone())
}

async fn update_sync_state(
    state: &AppState,
    channel_url: Option<String>,
    channel_name: Option<String>,
    is_playing: Option<bool>,
    client_id: &str,
    actor: Viewer,
) -> SyncState {
    let (previous, next) = {
        let mut playback = state.sync_state.write().await;
        let previous = playback.clone();
        let now = now_millis().max(previous.updated_at.saturating_add(1));
        let next = SyncState {
            active_channel_url: channel_url.clone(),
            active_channel_name: channel_name,
            is_playing: is_playing.unwrap_or(channel_url.is_some()),
            updated_at: now,
            updated_by: client_id.to_string(),
        };
        *playback = next.clone();
        (previous, next)
    };
    let now = next.updated_at;
    let action = activity_action(&previous, &next);

    if let Some(action) = action {
        let event = ActivityEvent {
            id: format!(
                "{now}-{client_id}-{}",
                ACTIVITY_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ),
            timestamp: now,
            account_name: actor.account_name,
            device_label: actor.device_label,
            action,
            from_channel: previous
                .active_channel_name
                .as_deref()
                .map(|name| bounded(name, 160)),
            to_channel: next
                .active_channel_name
                .as_deref()
                .map(|name| bounded(name, 160)),
        };
        let mut activity = state.activity.write().await;
        activity.push_back(event);
        activity
            .make_contiguous()
            .sort_by_key(|event| event.timestamp);
        while activity.len() > MAX_ACTIVITY_EVENTS {
            activity.pop_front();
        }
    }

    tracing::debug!(
        client_id = %client_id,
        channel_name = next.active_channel_name.as_deref().unwrap_or("stopped"),
        is_playing = next.is_playing,
        "sync state updated"
    );
    broadcast_snapshot(state).await;
    next
}

pub async fn sync_sse(
    Query(query): Query<SyncQuery>,
    State(state): State<AppState>,
    Extension(user): Extension<AuthenticatedUser>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    let client_id = query
        .client_id
        .filter(|id| id.len() <= 64)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let connection_token = CONNECTION_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let viewer = Viewer {
        viewer_id: viewer_id(&client_id),
        account_name: bounded(&user.display_name, 120),
        device_label: query
            .device_label
            .filter(|label| !label.trim().is_empty())
            .map(|label| bounded(&label, 80))
            .unwrap_or_else(|| "Unknown device".to_string()),
    };

    let rx = state.sync_tx.subscribe();
    {
        let mut viewers = state.viewers.write().await;
        if viewers
            .get(&client_id)
            .is_some_and(|entry| entry.principal != user.login)
        {
            return Err(StatusCode::CONFLICT);
        }
        let last_sequence = viewers
            .get(&client_id)
            .map(|entry| entry.last_sequence)
            .unwrap_or(0);
        viewers.insert(
            client_id.clone(),
            PresenceEntry {
                viewer,
                principal: user.login,
                connection_token,
                last_sequence,
            },
        );
    }
    let current = broadcast_snapshot(&state).await;
    tracing::info!(client_id = %client_id, "SSE client connected");

    let guard = ConnectionGuard {
        state: state.clone(),
        client_id,
        connection_token,
    };
    let stream = async_stream::stream! {
        let _guard = guard;
        if let Ok(json) = serde_json::to_string(&current) {
            yield Ok(Event::default().data(json));
        }

        let mut rx_stream = BroadcastStream::new(rx);
        while let Some(result) = rx_stream.next().await {
            if let Ok(snapshot) = result
                && snapshot.revision > current.revision
                && let Ok(json) = serde_json::to_string(&snapshot)
            {
                yield Ok(Event::default().data(json));
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ping"),
    ))
}

pub async fn sync_update(
    State(state): State<AppState>,
    Extension(user): Extension<AuthenticatedUser>,
    Json(payload): Json<SyncUpdateRequest>,
) -> impl IntoResponse {
    let _mutation_guard = state.sync_mutation_lock.lock().await;
    let actor =
        match authorize_mutation(&state, &payload.client_id, &user.login, payload.sequence).await {
            Ok(actor) => actor,
            Err(status) => return status,
        };

    if let Some(ref url) = payload.active_channel_url
        && is_channel_change(&state, url).await
        && let Some(title) = extract_channel_title(url)
        && let Some(channel_info) = state.channels.get(&title)
    {
        let upstream_url = channel_info.url.clone();
        let should_prewarm =
            state.upstream_manager.stream_url.read().await.as_ref() != Some(&upstream_url);
        if should_prewarm {
            let state_clone = state.clone();
            tokio::spawn(async move {
                if let Err(error) = prewarm(&state_clone, &title).await {
                    tracing::warn!(channel = %title, error = %error, "prewarm failed");
                }
            });
        }
    }

    update_sync_state(
        &state,
        payload.active_channel_url,
        payload.active_channel_name,
        payload.is_playing,
        &payload.client_id,
        actor,
    )
    .await;

    StatusCode::OK
}

pub async fn sync_delete(
    Query(query): Query<SyncDeleteQuery>,
    State(state): State<AppState>,
    Extension(user): Extension<AuthenticatedUser>,
) -> impl IntoResponse {
    let _mutation_guard = state.sync_mutation_lock.lock().await;
    let client_id = match query.client_id {
        Some(client_id) => client_id,
        None => return StatusCode::BAD_REQUEST,
    };
    let actor = match authorize_mutation(
        &state,
        &client_id,
        &user.login,
        query.sequence.unwrap_or(0),
    )
    .await
    {
        Ok(actor) => actor,
        Err(status) => return status,
    };
    update_sync_state(&state, None, None, Some(false), &client_id, actor).await;
    StatusCode::OK
}

pub fn extract_channel_title(url: &str) -> Option<String> {
    let pos = url.find("/channel/")?;
    let rest = &url[pos + 9..];
    let title = rest.split('/').next().unwrap_or(rest);
    (!title.is_empty()).then(|| urlencoding::decode(title).unwrap_or_default().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(url: Option<&str>, playing: bool) -> SyncState {
        SyncState {
            active_channel_url: url.map(str::to_string),
            active_channel_name: url.map(str::to_string),
            is_playing: playing,
            ..SyncState::default()
        }
    }

    #[test]
    fn classifies_shared_playback_activity() {
        assert_eq!(
            activity_action(&state(None, false), &state(Some("a"), true)),
            Some(ActivityAction::Started)
        );
        assert_eq!(
            activity_action(&state(Some("a"), true), &state(Some("b"), true)),
            Some(ActivityAction::Switched)
        );
        assert_eq!(
            activity_action(&state(Some("a"), true), &state(Some("a"), false)),
            Some(ActivityAction::Paused)
        );
        assert_eq!(
            activity_action(&state(Some("a"), false), &state(Some("a"), true)),
            Some(ActivityAction::Resumed)
        );
        assert_eq!(
            activity_action(&state(Some("a"), true), &state(None, false)),
            Some(ActivityAction::Stopped)
        );
    }
}
