use crate::proxy::UpstreamManager;
use crate::state::{AppConfig, AppState};
use crate::sync::{SyncSnapshot, SyncState};
use bytes::Bytes;
use dashmap::DashMap;
use m3u_parser::M3uParser;
use std::{
    collections::{HashMap, VecDeque},
    io::Error,
    sync::{Arc, atomic::AtomicU64},
};
use tokio::sync::{Mutex, RwLock, broadcast};
use urlencoding::encode;

// Sadly the m3u_parser crate swallows parsing errors completely
// We can't propagate them via api
pub async fn load_playlist() -> AppState {
    let config = AppConfig::load().expect("failed to load Config");
    let url = config.clone().upstream_m3u_url;

    // Presence and playback changes share one snapshot stream.
    let (sync_tx, _) = broadcast::channel::<SyncSnapshot>(32);

    let channels: DashMap<String, m3u_parser::Info> = DashMap::new();
    let mut channel_order: Vec<String> = Vec::new();
    let sender = UpstreamManager::channel(config.stream_broadcast_capacity.max(64));

    let mut playlist = M3uParser::new(None);
    playlist.parse_m3u(&url, false, false).await;
    for m in playlist.get_vector().iter() {
        channels.insert(m.title.clone(), m.clone());
        channel_order.push(m.title.clone());
    }

    let app_state = AppState {
        config,
        channels: Arc::new(channels),
        channel_order: Arc::new(channel_order),
        upstream_manager: UpstreamManager::new(sender),
        sync_state: Arc::new(RwLock::new(SyncState::default())),
        viewers: Arc::new(RwLock::new(HashMap::new())),
        activity: Arc::new(RwLock::new(VecDeque::new())),
        sync_revision: Arc::new(AtomicU64::new(0)),
        sync_mutation_lock: Arc::new(Mutex::new(())),
        sync_publish_lock: Arc::new(Mutex::new(())),
        sync_tx,
    };

    app_state
}

pub fn serialize_playlist(state: &AppState, host: &str) -> Result<bytes::Bytes, Error> {
    let mut out = String::with_capacity(state.channels.len() * 160);
    out.push_str("#EXTM3U\n");

    // Iterate in original playlist order
    for title in state.channel_order.iter() {
        let Some(entry) = state.channels.get(title) else {
            continue;
        };
        let info = entry.value();

        // EXTINF line
        out.push_str("#EXTINF:-1 ");

        out.push_str(&format!(
            r#"tvg-id="{}" tvg-name="{}" tvg-logo="{}" group-title="{}",{}"#,
            info.tvg.id, info.tvg.name, info.logo, info.category, info.title,
        ));

        out.push('\n');

        // Proxied URL - use the requesting host so it works via Tailscale or any hostname
        // The host header already includes the port if non-standard
        let proxied_url = format!("http://{}/channel/{}", host, encode(&info.title));

        out.push_str(&proxied_url);
        out.push('\n');
    }

    Ok(Bytes::from(out))
}

pub fn serialize_guest_playlist(host: &str) -> Result<bytes::Bytes, Error> {
    let mut out = String::with_capacity(128);
    out.push_str("#EXTM3U\n");

    // EXTINF line
    out.push_str("#EXTINF:-1 ");
    out.push_str(r#"tvg-id="live" tvg-name="live" tvg-logo="" group-title="Guest",live"#);
    out.push('\n');

    // Guest URL
    let guest_url = format!("http://{}/guest", host);
    out.push_str(&guest_url);
    out.push('\n');

    Ok(Bytes::from(out))
}

/*
 * Rewrite an arbitrary playlist so every channel streams through the proxy.
 * Used by "Just me": the frontend pastes an IPTV link, the proxy fetches it
 * server-side (no CORS), and channel URLs become `/stream?url=...&title=...`.
 */
pub fn serialize_custom_playlist(channels: &[m3u_parser::Info], host: &str) -> Result<bytes::Bytes, Error> {
    let mut out = String::with_capacity(channels.len() * 200);
    out.push_str("#EXTM3U\n");

    for info in channels {
        // EXTINF line
        out.push_str("#EXTINF:-1 ");

        out.push_str(&format!(
            r#"tvg-id="{}" tvg-name="{}" tvg-logo="{}" group-title="{}",{}"#,
            info.tvg.id, info.tvg.name, info.logo, info.category, info.title,
        ));

        out.push('\n');

        // Proxied URL - use the requesting host so it works via Tailscale or any hostname
        let proxied_url = format!(
            "http://{}/stream?url={}&title={}",
            host,
            encode(&info.url),
            encode(&info.title),
        );

        out.push_str(&proxied_url);
        out.push('\n');
    }

    Ok(Bytes::from(out))
}
